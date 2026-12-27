//! The object-model context that ties the foundation together (`ROADMAP.md`
//! §3).
//!
//! [`nanbox`](crate::nanbox), [`shape`](crate::shape), [`object`](crate::object),
//! [`heap`](crate::heap), [`atom`](crate::atom), and [`gc`](crate::gc) are
//! independent pieces; a running engine needs them bundled behind one handle. A
//! `Realm` owns:
//! - the managed [`Heap`] of objects,
//! - the shared **root [`Shape`]** every object's layout descends from (so
//!   identically-structured objects share hidden classes across the realm), and
//! - the realm's [`AtomTable`] for interned property keys.
//!
//! It exposes the operations a VM performs on the heap — allocate an object, get
//! and set properties (as [`NanBox`] values addressed by [`Handle`]), and run a
//! collection from a root set — so the eventual VM migration targets this one
//! API rather than wiring the pieces together itself.
//!
//! Pure, safe `alloc`-only Rust.
//!
//! [`Heap`]: crate::heap::Heap
//! [`Shape`]: crate::shape::Shape
//! [`AtomTable`]: crate::atom::AtomTable
//! [`NanBox`]: crate::nanbox::NanBox
//! [`Handle`]: crate::heap::Handle

mod args_fast;
pub use args_fast::ARGS_CELLS;
pub(crate) mod assign_fast;
pub(crate) mod builtins_fast;
pub(crate) mod coll_fast;
mod coll_index;
mod concat_fast;
pub(crate) mod date_fields;
mod fn_chain;
mod forin_cache;
#[cfg(feature = "std")]
mod fork;
mod template;
pub use fn_chain::FnChain;
#[cfg(all(feature = "jit", jit_native))]
pub(crate) use forin_cache::{ForInSite, KeyTable, NO_SLOT};
pub(crate) use template::CellTemplate;
mod gen_state;
mod key_memo;
mod method_names;
pub(crate) mod snap_access;
mod sym_memo;
use method_names::MethodNames;
mod text_memo;
mod weak_coll;
pub(crate) use text_memo::{AccHit, TextHit, getkey_enabled};
#[cfg(all(feature = "jit", jit_native))]
pub(crate) use text_memo::{KeyTextLayout, jit_key_text_layout};
mod lit_cells;
#[cfg(all(feature = "jit", jit_native))]
pub(crate) use key_memo::{KeyMemoLayout, jit_key_memo_layout};
pub use lit_cells::LitCells;
mod private_fast;
pub use private_fast::{JIT_PRIV_WAYS, JitPrivEntry, JitPrivWay, PrivCache};
mod field_cache;
pub use field_cache::FieldCache;
pub(crate) mod hidden_layout;
mod inst_memo;
pub(crate) mod json_fast;
mod msg_text;
mod pow5_tables;
#[cfg(feature = "regex")]
mod regex_groups;
pub(crate) mod ryu;
#[cfg(test)]
mod shortest;
mod spread_fast;
mod str_key_fast;
mod str_switch;
mod typed_fast;
pub(crate) mod typed_methods;
pub use coll_index::CollIndex;
#[cfg(all(feature = "jit", jit_native))]
pub(crate) use coll_index::jit_counts_layout as jit_coll_index_counts;
#[cfg(all(feature = "jit", jit_native))]
pub(crate) use coll_index::jit_slots_layout as jit_coll_index_layout;
pub use str_switch::{SwitchMemo, switch_key_order};
#[cfg(all(feature = "jit", jit_native))]
pub(crate) use str_switch::{SwitchMemoLayout, jit_switch_memo_layout};
#[cfg(all(feature = "jit", jit_native))]
pub(crate) use typed_fast::typed_elems_seen;
pub(crate) mod handle_map;
pub(crate) mod host_roots;

use crate::atom::{Atom, AtomTable};
use crate::cell::Cell;
use crate::gc::{self, Stats};
use crate::heap::{Handle, Heap};
use crate::nanbox::NanBox;
use crate::nbexec::{
    coerce_typed, decode_bigint_element, decode_typed_element, encode_bigint_element,
    encode_typed_element, is_bigint_kind,
};
use crate::object::Object;
use crate::rope::Rope;

/// How many regex literal (source, flags) pairs `Realm::new_regexp` shares.
const REGEXP_LITERAL_MEMOS: usize = 4;
/// How many unobserved RegExp cells `Realm::regexp_lend_pool` keeps.
const REGEXP_LEND_POOL: usize = 4;

/// How many entries `Realm::aux_links` has (a power of two: an array's
/// entry is at its slot index's low bits).
pub(crate) const AUX_LINKS: usize = 256;

/// Whether `key` names a property an array keeps among its named ones (in
/// its auxiliary object) rather than in its element store: neither
/// `length` nor index-like (what `nbvm::vm_get_prop` reads from the store,
/// conservatively by its first character).
#[inline]
#[must_use]
pub(crate) fn array_named_key(key: &str) -> bool {
    key != "length"
        && key
            .as_bytes()
            .first()
            .is_some_and(|c| !c.is_ascii_digit() && *c != b'-')
}

/// An entry of `Realm::aux_links`: the array whose `NanBox` bits are `cell`
/// has the auxiliary object whose bits are `aux` (its `aux_props` entry) and
/// is not host-exotic. `cell` is `u64::MAX`, no value's bits, while the
/// entry is empty. Read by compiled code (`#[repr(C)]`, at fixed offsets).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AuxLink {
    pub(crate) cell: u64,
    pub(crate) aux: u64,
}

impl AuxLink {
    /// An empty entry.
    pub(crate) const EMPTY: Self = Self {
        cell: u64::MAX,
        aux: u64::MAX,
    };
}

/// `Realm::regexp_proof_mirror`'s copy of the host's RegExp-protocol proof:
/// the prototype, its key epoch, per proved method its slot and value bits,
/// and the cell-swap count.
pub(crate) type RegexpProofMirror = (Handle, u32, [(u32, u64); 5], u32);

/// One `Realm::regexp_literal_memo` entry: a literal's source, its flags and
/// the program they compile to once known.
type RegexpLiteralMemo = (
    alloc::rc::Rc<[u8]>,
    alloc::rc::Rc<str>,
    builtins_fast::MemoProgram,
);
use crate::shape::Shape;
use alloc::rc::Rc;

/// A [`Realm::typed_length_memo`] stamp: the concrete prototype and
/// `%TypedArray%.prototype` handles, their key epochs, and `cell_swaps`.
type TypedLengthStamp = (u64, u64, u32, u32, u32);

/// How many distinct typed-array prototypes
/// [`Realm::typed_len_protos`] records before compiled code's inline
/// `.length` gives up (the intrinsic concrete prototypes plus a few
/// subclasses').
const TYPED_LEN_PROTOS_MAX: usize = 16;

/// How many objects (the receiver included) a property site's prototype-chain
/// cache records at most ([`Realm::chain_cache_fill`]). Node's stream classes
/// alone are seven levels deep (`Hash` → `LazyTransform` → `Transform` →
/// `Duplex` → `Readable` → `Stream` → `EventEmitter`), so a property added to
/// such an instance needs a chain of nine.
const CHAIN_FILL_DEPTH: usize = 16;

/// The longest array whose `shift()` scans its elements for a hole to skip
/// the prototype-chain proof (`Realm::array_shift_fast`).
const SHIFT_SCAN_MAX: usize = 16;

/// How many natively resumed generators may run nested at once
/// ([`Realm::vm_gen_native`]); a deeper resumption takes the Rust path.
pub(crate) const GEN_NATIVE_MAX: usize = 32;
use alloc::vec::Vec;

/// Hidden `[[PromiseState]]` slot for a **Promise subclass** instance
/// (`class P extends Promise`): its value is the handle of the backing
/// `Cell::Promise` that carries the real settlement state, which
/// [`Realm::promise_state`] follows so every promise operation works on the
/// subclass instance. `\u{0}`-prefixed like every other internal slot key.
pub(crate) const PROMISE_STATE_SLOT: &str = "\u{0}PromiseState";

/// The hidden internal-slot key under which a `Temporal.*` instance stashes its
/// immutable data carrier ([`Cell::TemporalData`]). The instance itself is an
/// ordinary extensible object; [`Realm::temporal_at`] reads this slot to recover
/// the branded record. `\u{0}`-prefixed like every other internal slot key, so
/// it never enumerates (`Object.keys`/`getOwnPropertyNames`).
pub(crate) const TEMPORAL_SLOT: &str = "\u{0}temporal";

/// The hidden internal-slot key that brands an ordinary object as an
/// **`[[IsHTMLDDA]]`** exotic object (the Annex-B `document.all` value, exposed to
/// Test262 as `$262.IsHTMLDDA`). The object is otherwise an ordinary extensible
/// object (so `defineProperty`, a `[[Prototype]]`, `instanceof`, etc. all work),
/// but its presence makes `typeof` report `"undefined"`, `ToBoolean` report
/// `false`, loose equality with `null`/`undefined` report `true`, and its
/// `[[Call]]` return `null`. `\u{0}`-prefixed so it never enumerates.
pub(crate) const HTMLDDA_SLOT: &str = "\u{0}htmldda";

/// Bytes-per-element for each typed-array `kind` (index into the engine's
/// `TYPED_ARRAY_KINDS` table: Int8, Uint8, Uint8Clamped, Int16, Uint16, Int32,
/// Uint32, Float32, Float64, BigInt64, BigUint64). A `kind` outside the table
/// reads as size 1.
// Indexed by kind (see `TYPED_ARRAY_KINDS`); kind 11 = `Float16Array` (2 bytes).
const TYPED_ELEM_SIZE: [usize; 12] = [1, 1, 1, 2, 2, 4, 4, 4, 8, 8, 8, 2];

/// The byte size of one element of typed-array `kind`.
#[must_use]
pub fn typed_elem_size(kind: u8) -> usize {
    TYPED_ELEM_SIZE.get(kind as usize).copied().unwrap_or(1)
}

/// A shape and the key strings `Object.keys` lists for it (see
/// `builtins_fast::plain_enumerable_key_ropes`).
type ShapeKeyRopes = (Rc<crate::shape::Shape>, Rc<[Rope]>);

/// A shape, the key String cells `Object.keys` lists for it and each key's
/// slot in the shape (see `builtins_fast::plain_enumerable_key_slots`).
type ShapeKeyStrings = (Rc<crate::shape::Shape>, Rc<[NanBox]>, Rc<[u32]>);

/// A dictionary-mode object (raw handle), its key epoch, and the key String
/// cells `Object.keys` listed for it then (see
/// `builtins_fast::dict_enumerable_key_strings`).
type DictKeyStrings = (u64, u32, Rc<[NanBox]>);

/// How many slices in a row of one string walk its rope (see
/// [`Realm::new_string_slice_tree`]) before it is flattened instead.
const TREE_SLICE_REPEAT: u32 = 32;

/// A live bytecode-VM activation as a stack trace sees it
/// ([`Realm::vm_frames`]).
#[derive(Clone, Copy, Debug)]
pub struct FrameRec {
    /// The function's id in the VM function table.
    pub func: u32,
    /// [`FrameRec::CONSTRUCT`], [`FrameRec::ASYNC`].
    pub flags: u32,
    /// Where the activation is, noted when it called out (valid while it is
    /// not the innermost one; the innermost one's is [`Realm::vm_site`]):
    /// `0` unknown, an even `(pc + 1) << 1` for its bytecode pc (see
    /// [`FrameRec::pc_site`]), an `op address | 0b01` for an op compiled
    /// code handed back, or a `cache address | 0b11` for the property site
    /// of compiled code whose inline cache that is (both mapped likewise), mapped to its function, pc and inlined activations
    /// when a stack is captured (it may be an activation's a compiled
    /// caller entered with no record of its own).
    pub site: u64,
    /// The activation's `this` (a trace names a method's receiver type).
    pub this: NanBox,
    /// The function value called, when the call site knew it (`undefined`
    /// otherwise): a trace names a method by its closure's `name`.
    pub callee: NanBox,
    /// With a compiled-code [`Self::site`]: the register window of the
    /// compiled activation it is an op of (`0` unknown), which holds the
    /// receivers and callees of the calls it inlined (see
    /// [`Realm::vm_site_regs`]).
    pub regs: u64,
}

impl FrameRec {
    /// A `[[Construct]]` activation (`at new F`).
    pub const CONSTRUCT: u32 = 1;
    /// A resumed `async` function or generator (`at async f`).
    pub const ASYNC: u32 = 2;
    /// An eval code body (no function id: see [`Realm::vm_eval_pos`]).
    pub const EVAL: u32 = 4;
    /// The callee of a proper tail call, above the caller it replaced.
    pub const TAIL: u32 = 8;
    /// A built-in function's activation (`at Array.map (<anonymous>)`): its
    /// `func` is [`FrameRec::NATIVE_FUNC`], its `callee` the built-in (or a
    /// [`crate::nbvm::stack_trace::NativeName`] code when the VM runs one
    /// without its function value at hand) and its `this` the receiver.
    pub const NATIVE: u32 = 16;
    /// The `func` of a [`FrameRec::NATIVE`] record (no VM function's id).
    pub const NATIVE_FUNC: u32 = u32::MAX - 1;

    /// The site word of bytecode pc `pc`.
    #[inline(always)]
    #[must_use]
    pub const fn pc_site(pc: usize) -> u64 {
        (pc as u64 + 1) << 1
    }
}

/// An object-model context: the heap, the shared root shape, and the atom table.
pub struct Realm {
    heap: Heap<Cell>,
    root_shape: Rc<Shape>,
    /// The `{length, name}` layout every built-in function's own-property
    /// object starts with (see [`Realm::init_builtin_fn_props`]), made on
    /// first use.
    builtin_fn_shape: Option<Rc<Shape>>,
    /// The `{constructor}` layout of a VM function's fresh `prototype` object
    /// and the `{prototype, marker}` layout of its own-property object, with
    /// the marker key they were grown for (see
    /// [`Realm::init_vm_fn_prototype`]), made on first use.
    vm_fn_proto_shapes: Option<(Rc<Shape>, Rc<Shape>, Rc<str>)>,
    /// The one-key layout of an `ArrayBuffer` object (its hidden byte-store
    /// slot, non-enumerable by layout alone), with the key it was grown for
    /// (see [`Realm::new_hidden_slot_object`]), made on first use.
    hidden_slot_shape: Option<(Rc<Shape>, Rc<str>)>,
    /// The VM closures that owe their `MakeConstructor` properties (see
    /// [`Realm::defer_vm_fn_prototype`]): every closure whose cell has
    /// `owes_proto` set is here (a closure materialized on its own since may
    /// be too, and is skipped). Weak: a collection drops the dead ones.
    /// Raw handles (compiled code appends to it, see
    /// `Realm::jit_owed_offsets`).
    owed_fn_protos: Vec<u64>,
    /// How many of `owed_fn_protos`' first entries are known to name old
    /// objects (survivors of the last collection, which a minor collection
    /// cannot free): a minor collection prunes only the entries past it.
    /// Without it, every minor collection rechecked the closures that had
    /// ever survived one, however long ago (they leave only with a full
    /// collection), which grew with the program's run.
    owed_fn_protos_old: usize,
    /// The weak collections, finalization registries, `WeakRef` kept list
    /// and owed cleanups (see `realm::weak_coll`).
    weak: weak_coll::WeakState,
    /// The own-property object an owing closure presents to a reader (see
    /// [`Realm::defer_vm_fn_prototype`]): its `prototype` (non-enumerable,
    /// non-configurable, writable) and constructible marker, exactly the keys
    /// and attributes materializing gives it. Not in the heap and never
    /// written; its `prototype` slot holds no value a reader may use (every
    /// reader of that value materializes the closure first).
    owed_fn_props: Option<Object>,
    /// The `{value, done}` layout of an iterator result object (see
    /// `Realm::new_iter_result`), grown from `root_shape` once.
    iter_result_shape: Option<Rc<Shape>>,
    /// The layouts of a sync / an async generator object (its one hidden
    /// state slot; see `Realm::new_generator_object`), grown from
    /// `root_shape` once each.
    gen_shapes: [Option<Rc<Shape>>; 2],
    /// The layouts of the `arguments` objects [`Realm::new_arguments_object`]
    /// makes, by `3 * argc + kind` (unmapped, mapped, mapped with its
    /// parameter cells; see `args_fast`), made on first use.
    args_shapes: alloc::vec::Vec<Option<Rc<Shape>>>,
    /// Whether any `arguments` object ever had VM parameter cells attached
    /// (`Realm::attach_argument_cells`), so the hosts' "is it mapped"
    /// checks cost nothing until one has.
    args_cells_attached: bool,
    atoms: AtomTable,
    /// The in-flight incremental collection's marker, present only while an
    /// incremental marking cycle is running. The write barrier shades stored
    /// references into it so concurrent mutation stays sound.
    incremental: Option<gc::IncrementalMarker>,
    /// Whether `incremental` is set (an interleaved marking cycle is running):
    /// read by compiled code, which then leaves every reference store to the
    /// write barrier's helper.
    jit_marking: bool,
    /// Whether a new dense array needs no explicit `[[Prototype]]` record
    /// (see [`new_array`](Realm::new_array)): the running realm's
    /// `%Array.prototype%` is the derived default. Compiled code's inline
    /// array allocation tests it.
    #[cfg_attr(not(all(feature = "jit", jit_native)), allow(dead_code))]
    jit_array_proto_default: bool,
    /// Whether [`link_vm_fn_proto`](Realm::link_vm_fn_proto) is a no-op in
    /// this (single) realm: a new VM closure's `[[Prototype]]` is the
    /// recorded default (`vm_fn_default_proto` is `%Function.prototype%`).
    /// Compiled code's inline closure allocation requires it set. In a
    /// created realm: a new closure there needs nothing but its cell with
    /// [`Realm::jit_vmfn_realm`] in its realm byte — the realm's own
    /// `%Function.prototype%` is its default record, and it may owe its
    /// `prototype` (`may_owe_in_created_realm`). Cleared by every change of
    /// the running realm or its records, set again by the next closure
    /// [`link_vm_fn_proto`](Realm::link_vm_fn_proto) links.
    jit_vmfn_plain: bool,
    /// The realm byte (`Cell::VmFunction::realm`) of a closure made now:
    /// the running realm's number in a created realm with default-prototype
    /// records ([`Realm::realm_defaults`]), else `0` (the main realm's, or
    /// a realm whose closures the per-slot table records). Compiled code's
    /// inline closure allocation writes it, and in a run with several
    /// realms makes a closure inline only while it is not `0`.
    jit_vmfn_realm: u8,
    /// `default_object_proto` as an object's raw `proto` word (`NO_PROTO` for
    /// none): what compiled code's inline `Op::NewObject` gives the new object.
    #[cfg_attr(not(all(feature = "jit", jit_native)), allow(dead_code))]
    jit_default_proto: u64,
    /// Monotonic counter giving each `Symbol` a unique identity.
    next_symbol_id: u64,
    /// Maps a symbol's id back to its heap handle, so a symbol used as a property
    /// key (stored as `\0sym:{id}`) can be recovered (e.g. by
    /// `Object.getOwnPropertySymbols`).
    symbols_by_id: alloc::collections::BTreeMap<u64, Handle>,
    /// The keys entered into any handle-keyed side table (`aux_props`,
    /// `native_protos`, the array flag sets, `fn_source`, …) since the last
    /// collection, in no particular order and possibly repeated. Every other
    /// entry predates that collection, so its key and its value both
    /// survived it and are old: a minor collection (which presumes every old
    /// object alive) can neither prune it nor needs to expand it, and
    /// visits only these — so its cost does not grow with the tables.
    gc_side_log: Vec<u64>,
    /// As `gc_side_log`, for the ids entered into `symbols_by_id`.
    gc_symbol_log: Vec<u64>,
    /// Set by a compaction, which keeps ages (so young survivors' entries
    /// predate the logs): the next minor collection walks the tables whole.
    gc_side_walk_all: bool,
    /// Lazily-created `.prototype` objects for constructor functions, keyed by
    /// the closure's function id. (Keyed by id, not handle, so it survives a
    /// moving collection; distinct closures sharing an id share a prototype — a
    /// bounded approximation, see `[[latent-engine-conformance-bugs]]`.)
    fn_protos: alloc::collections::BTreeMap<u32, Handle>,
    /// The function handle to use as a prototype's `constructor` back-reference,
    /// keyed by function id (the most recent closure created for that id). Set when
    /// a function is allocated; read when its `.prototype` is first materialized so
    /// `Foo.prototype.constructor === Foo` (and thus `instance.constructor`). Same
    /// id-keyed, GC-quiescent caveat as `fn_protos`.
    fn_ctor: alloc::collections::BTreeMap<u32, Handle>,
    /// Auxiliary named-property objects for non-object cells (arrays, functions),
    /// which have no inline object part. Keyed by the cell's handle. Not a GC root
    /// and not relocated on a moving collection — sound only because collection is
    /// never driven mid-execution (see `[[latent-engine-conformance-bugs]]`).
    aux_props: handle_map::HandleKeyedMap<Handle>,
    /// The most recently made or used array → auxiliary object links,
    /// direct-mapped by the array's slot index ([`AuxLink`]): a cache of
    /// `aux_props` for an array's named-property read, which compiled code
    /// makes with no hash probe. An entry is made when an array gains its
    /// auxiliary object or is read through it; the whole table is emptied
    /// before every collection (so no entry outlives its array into a sweep
    /// that may free it: the slot's next cell has another generation, so
    /// other bits, until the next collection empties the table) and the two
    /// entries a cell swap touches with it (`aux_links_clear`).
    aux_links: alloc::boxed::Box<[AuxLink; AUX_LINKS]>,
    /// Whether `aux_links` may hold an entry (set by every link made): a
    /// program that links no array empties nothing at its collections.
    aux_links_used: bool,
    /// Literal source text of a user function/method/arrow/class, keyed by the
    /// callable's handle — the exact byte slice of the defining production (the
    /// `function`/`get`/`set`/`*`/`async`/`class` keyword or method key through
    /// the closing `}`), retained for `Function.prototype.toString` (ECMA-262
    /// 20.2.3.5) and `String(fn)` / `"" + fn`. Absent for built-ins and
    /// dynamically-built (`Function` constructor) functions, which render the
    /// NativeFunction form instead. Same handle-keyed, non-GC-root caveat as
    /// `aux_props`; the value holds no handles, so relocation cannot corrupt it.
    fn_source: alloc::collections::BTreeMap<u64, alloc::rc::Rc<str>>,
    /// Handles of frozen arrays (`Object.freeze([...])`). Arrays have no inline
    /// object part to carry the flag; same handle-keyed, non-GC-root caveat as
    /// `aux_props`.
    frozen_arrays: alloc::collections::BTreeSet<u64>,
    /// Handles of sealed arrays (`Object.seal`/`freeze`) — same caveat.
    sealed_arrays: alloc::collections::BTreeSet<u64>,
    /// Handles of non-extensible arrays (`Object.preventExtensions`/`seal`/`freeze`)
    /// — element writes past the end are rejected. Same caveat.
    non_extensible_arrays: alloc::collections::BTreeSet<u64>,
    /// Handles of typed-array *views* that auto-track their backing (resizable)
    /// `ArrayBuffer`'s length — i.e. created with no explicit `length` argument
    /// over a resizable buffer. On `resize`, only these views recompute their
    /// element count to span the buffer; a fixed-length view keeps its `length`
    /// and instead becomes *out of bounds* when the buffer can no longer hold it.
    /// Non-GC-root: a stale entry for a dead handle is harmless.
    length_tracking_views: alloc::collections::BTreeSet<u64>,
    /// Whether one of [`length_tracking_views`](Realm::length_tracking_views)
    /// is over a growable Shared Data Block (see [`Realm::typed_view`]).
    shared_tracking: bool,
    /// Objects whose properties only the host models (module namespace exotic
    /// objects): a hosted VM run sends every property access on them to the
    /// host. Never pruned — such an object lives as long as its module record.
    host_exotic: alloc::collections::BTreeSet<u64>,
    /// Non-object cells (arrays, natives, …) some method-site cache recorded
    /// as a prototype-chain link (`builtins_fast::MethodSiteCache`): a change
    /// to such a cell's auxiliary object or `[[Prototype]]` bumps the
    /// prototype epoch (`crate::object::bump_proto_epoch`). Never pruned
    /// while the cell lives (a stale entry only costs a bump).
    pub(crate) watched_cells: handle_map::HandleKeyedMap<()>,
    /// Handles of arrays whose `length` property was made non-writable
    /// (`Object.defineProperty(arr, "length", {writable:false})`). An array's
    /// `length` is writable by default; this records the explicit demotion so the
    /// descriptor reports it and a later `length` redefine is validated. Same
    /// non-GC-root caveat as `frozen_arrays`.
    nonwritable_array_lengths: alloc::collections::BTreeSet<u64>,
    /// Set once a user installs an *integer-indexed accessor* on the default array
    /// prototype chain (`%Array.prototype%` or `%Object.prototype%`). The dense
    /// array-index write fast path in `assign_member_value` skips the prototype
    /// walk when an array's `[[Prototype]]` is the pristine `%Array.prototype%`
    /// (which normally has no inherited index setters); this flag makes that walk
    /// happen anyway, so an inherited setter (e.g. `Array.prototype[0] = set...`)
    /// fires on an absent-own index write. Latches on (never cleared); it only
    /// costs a prototype walk that was already spec-required in the rare programs
    /// that pollute those prototypes.
    proto_index_accessor_dirty: bool,
    /// The last chain [`array_chain_index_free`](Realm::array_chain_index_free)
    /// found free of index keys: `%Array.prototype%`'s auxiliary (named
    /// property) object and its prototype, with their key epochs then.
    chain_index_free_memo: Option<(u64, u32, u64, u32)>,
    /// The last typed-array prototype chain
    /// [`typed_accessor_intact`](Realm::typed_accessor_intact) proved reaches the
    /// built-in `length` getter: the concrete prototype and `%TypedArray%.prototype` with their key
    /// epochs (an accessor (re)definition bumps them too) and `cell_swaps` then.
    typed_length_memo: core::cell::Cell<Option<TypedLengthStamp>>,
    /// Every `[[Prototype]]` a typed array has been given (see
    /// [`note_typed_proto`](Realm::note_typed_proto)), up to
    /// [`TYPED_LEN_PROTOS_MAX`]: what
    /// [`jit_typed_len_refresh`](Realm::jit_typed_len_refresh) validates.
    typed_len_protos: Vec<Handle>,
    /// Sticky: some typed array may not reach the built-in `length` getter
    /// through one of [`typed_len_protos`](Realm::typed_len_protos) — it got
    /// own properties (an auxiliary object), a `null` prototype, or one
    /// prototype too many. Compiled code's inline `.length` is then off for good.
    typed_len_tainted: bool,
    /// The prototype epoch at which every typed array's `.length` was proved
    /// to be its `[[ArrayLength]]` slot (see
    /// [`jit_typed_len_refresh`](Realm::jit_typed_len_refresh)); `0` = not
    /// proved. Compiled code's inline typed `.length` requires it current.
    #[cfg_attr(not(all(feature = "jit", jit_native)), allow(dead_code))]
    jit_typed_len_stamp: u64,
    /// The prototype epoch at which [`iter_result_thenless`]
    /// (Realm::iter_result_thenless) last proved that no object on the
    /// chain from the default object prototype has a `then` property (each
    /// of them watched from then on); `0` = not proved.
    no_then_stamp: u64,
    /// One-slot memo of the most recent regex subject widened to UTF-16, kept
    /// because the matcher takes `&[u16]` and every `test`/`exec`/`split`/…
    /// otherwise re-transcodes the whole subject — making a match cost O(subject)
    /// even when the match itself is O(1) (`ROADMAP.md` §5.2).
    ///
    /// Keyed by the subject rope's **node identity**. That is sound precisely
    /// because the slot holds a clone of the rope: the node stays alive, so its
    /// address cannot be reused by a different string and a pointer match cannot
    /// be a false positive. Strings are immutable, so an identical node is
    /// identical content.
    ///
    /// Deliberately one slot. The win is a subject matched repeatedly — a
    /// `test`/`exec` loop, a global `replace`, a `split` — and a per-string cache
    /// would instead grow with every string a regex ever touches (the reverted
    /// rope `charCodeAt` memo did exactly that, taking peak RSS from 17.6 MB to
    /// 1.5 GB). Cost here is bounded by one subject, and it is released as soon
    /// as a different one is matched.
    regex_subject_units: Option<(Rope, alloc::rc::Rc<alloc::vec::Vec<u16>>)>,
    /// Interned one-code-unit strings for units below 256, indexed by unit
    /// (empty until first use). `s[i]`, `charAt`, a string `for-of` step,
    /// `split('')` and a one-unit `String.fromCharCode` all produce one-unit
    /// strings, and allocating a fresh cell for each made a character loop
    /// allocation-bound. A string value is immutable and `===` compares
    /// contents, so handing out one shared cell per unit is unobservable
    /// (strings cannot be WeakMap keys or WeakRef targets). The entries are GC
    /// roots ([`gc_roots`](Realm::gc_roots), and the minor path's side-table
    /// roots) and the table is dropped by a moving [`compact`](Realm::compact).
    unit_strings: alloc::vec::Vec<Option<Handle>>,
    /// [`unit_strings`](Self::unit_strings) as `NanBox` bits (`0`: none),
    /// at a fixed address for compiled code's in-line
    /// `String.fromCharCode(c)` (`jit::direct_call`), which revalidates an
    /// entry's handle generation and cell kind before using it.
    unit_bits: alloc::boxed::Box<[u64; 256]>,
    /// The interned `typeof` result strings, by `TYPE_NAMES` index (see
    /// [`type_name_string`](Realm::type_name_string)), filled on first use.
    type_name_strings: alloc::vec::Vec<Option<Handle>>,
    /// Where the last indexed read of a non-ASCII flat string stopped: the
    /// string and the (byte, UTF-16 unit) boundary of the character read. UTF-8
    /// cannot be indexed by unit in O(1), so `for (i…) s[i]` over such a string
    /// resumes the scan here instead of from the start each time (linear, not
    /// quadratic). One slot, like `regex_subject_units`, for the same reasons.
    unit_cursor: Option<(Rope, usize, usize)>,
    /// Where the last [`new_string_slice`](Realm::new_string_slice) of a
    /// non-ASCII flat string started: the string and that (byte, UTF-16 unit)
    /// boundary, so `s.substring(i)` over increasing `i` resumes the scan
    /// instead of starting over (linear, not quadratic). Separate from
    /// `unit_cursor` because a loop typically reads the slice it just made.
    /// Boxed: the realm is moved by value on every host call, so a rarely
    /// used field costs a word, not three.
    slice_cursor: Option<alloc::boxed::Box<(Rope, usize, usize)>>,
    /// The rope the last [`new_string_slice_tree`](Realm::new_string_slice_tree)
    /// walked and how many walks in a row it has had: a string sliced over
    /// and over is flattened once instead of walked every time.
    tree_slice: Option<alloc::boxed::Box<(crate::rope::RopeId, u32)>>,
    /// How many times [`swap_cell_state`](Realm::swap_cell_state) has moved one
    /// cell's contents into another handle: a cache that identifies objects by
    /// handle and key epoch (`builtins_fast::ChainKeyCache`) is only valid
    /// while this is unchanged.
    cell_swaps: u32,
    /// The `for-in` key lists by receiver shape (`forin_cache`), made on
    /// first use. Boxed: the realm is moved by value on every host call.
    for_in_cache: Option<alloc::boxed::Box<forin_cache::ForInCache>>,
    /// An object-literal method definition's names by key String
    /// (`Realm::method_names`), made on first use.
    method_names: Option<alloc::boxed::Box<MethodNames>>,
    /// The String-key slot memo (`key_memo`), made on first use.
    key_memo: core::cell::OnceCell<alloc::boxed::Box<key_memo::KeyMemo>>,
    /// The Symbol-key slot memo (`realm::sym_memo`), made on first use.
    sym_memo: core::cell::OnceCell<alloc::boxed::Box<sym_memo::SymMemo>>,
    /// The address of the memo's entries once it is made, else `0`: what
    /// compiled code probes (`key_memo::KeyMemoLayout`).
    key_memo_entries: core::cell::Cell<usize>,
    /// The String-key text memo (`text_memo`), made on first use.
    key_text: core::cell::OnceCell<alloc::boxed::Box<text_memo::KeyText>>,
    /// The address of the text memo's entries once it is made, else `0`:
    /// what compiled code probes (`text_memo::KeyTextLayout`).
    key_text_entries: core::cell::Cell<usize>,
    /// Compiled programs by `(source, flags)`, most recently used last: every
    /// evaluation of a regex literal creates a new RegExp object (so a literal
    /// in a loop is a fresh object per iteration), but they share one compiled
    /// program, which depends on nothing else.
    #[cfg(feature = "regex")]
    regex_programs: core::cell::RefCell<alloc::vec::Vec<builtins_fast::RegexProgram>>,
    /// The shared ropes of the small integers' strings (see
    /// `builtins_fast::number_rope`), filled on first use.
    number_ropes: core::cell::RefCell<alloc::vec::Vec<Option<Rope>>>,
    /// A direct-mapped memo of string-literal values, keyed by the address of
    /// the literal text in its bytecode: the rope and the one cell holding it
    /// (see `builtins_fast::new_literal_string`). The cells are GC roots and the
    /// memo is dropped by a moving [`compact`](Realm::compact).
    literal_ropes: alloc::vec::Vec<Option<(usize, Rope, Handle)>>,
    /// Compiled code's string-literal words (see `lit_cells`), as weak
    /// references: the handles of the live ones are GC roots.
    lit_cells: Vec<alloc::rc::Weak<LitCells>>,
    /// The registry length at which its dead entries are next dropped.
    lit_cells_prune: usize,
    /// The key strings of the last plain-keyed shape `Object.keys` listed
    /// (see `builtins_fast::plain_enumerable_key_ropes`).
    key_ropes: core::cell::RefCell<Option<ShapeKeyRopes>>,
    /// The key String cells `Object.keys` last handed out per plain-keyed
    /// shape (see `builtins_fast::plain_enumerable_key_strings`). The cells
    /// are GC roots and the memo is dropped by a moving
    /// [`compact`](Realm::compact).
    key_strings: alloc::vec::Vec<Option<ShapeKeyStrings>>,
    /// The `key_strings` entry the next layout replaces once all are taken.
    key_strings_next: usize,
    /// The key String cells `Object.keys` last handed out per plain
    /// dictionary-mode object, valid while its key epoch is unchanged (see
    /// `builtins_fast::dict_enumerable_key_strings`). GC roots, dropped by a
    /// moving [`compact`](Realm::compact) as `key_strings` is.
    dict_key_strings: alloc::vec::Vec<Option<DictKeyStrings>>,
    /// Remembered shaped-into-shaped merges (`{ k: v, ...src }`), by the
    /// target's and the source's layouts (see `spread_fast::MergePlan`).
    merge_plans: alloc::vec::Vec<Option<spread_fast::MergePlan>>,
    /// Remembered object rests (`{ a, b, ...rest } = src`), by the source's
    /// layout and the excluded keys (see `spread_fast::RestPlan`).
    rest_plans: alloc::vec::Vec<Option<spread_fast::RestPlan>>,
    /// `Object.assign`'s plain-copy proofs, kept from one call to the next
    /// (see `assign_fast`), for the host's built-in and the VM's fast call
    /// alike.
    assign_memo: assign_fast::AssignMemo,
    /// The property cache of the VM's `.length` read (`Op::ArrayLen`, which
    /// has no cache of its own) on an ordinary object: a `get length()`
    /// accessor of a class, a plain `{ length }` record. Shared by every
    /// such read (a cache validates its receiver and chain on each hit), and
    /// taken out for the length of one.
    pub(crate) len_cache: Option<alloc::boxed::Box<crate::ic::PropertyCache>>,
    /// The hidden-state layout of a live Set/Map iterator (see
    /// `hidden_layout`), learned from the first one the bytecode VM steps.
    pub(crate) coll_iter_layout: Option<hidden_layout::HiddenLayout<2>>,
    /// The bits of the last `next` method a built-in iterator step found
    /// to be the shared built-in one (`N_GEN_ITER_NEXT`), so the next step
    /// with that very value skips the check (a handle's bits name one live
    /// cell: a freed one's slot is reused under another generation), or 0.
    pub(crate) coll_iter_next: u64,
    /// For compiled code: the shape word of `coll_iter_layout` (0 while
    /// none is learned) and its two slots, in its keys' order
    /// ([`Realm::set_coll_iter_layout`]).
    #[cfg_attr(not(all(feature = "jit", jit_native)), allow(dead_code))]
    pub(crate) coll_iter_shape: u64,
    #[cfg_attr(not(all(feature = "jit", jit_native)), allow(dead_code))]
    pub(crate) coll_iter_slots: [u32; 2],
    /// The hidden-state layout of a snapshot-buffer built-in iterator (see
    /// `hidden_layout`), learned likewise.
    pub(crate) buf_iter_layout: Option<hidden_layout::HiddenLayout<3>>,
    /// The hidden-state layout of a lazy String Iterator (see
    /// `hidden_layout`), learned likewise.
    pub(crate) str_iter_layout: Option<hidden_layout::HiddenLayout<2>>,
    /// The hidden-state layout of a live RegExp String Iterator (matcher,
    /// subject, flag bits; not done), learned likewise.
    pub(crate) rsi_layout: Option<hidden_layout::HiddenLayout<3>>,
    /// The layouts of recent RegExps' named-groups objects (see
    /// `regex_groups`).
    #[cfg(feature = "regex")]
    groups_shapes: alloc::vec::Vec<regex_groups::GroupsShape>,
    /// The hidden-state layout of a live Array Iterator (see
    /// `hidden_layout`), learned likewise.
    pub(crate) arr_iter_layout: Option<hidden_layout::HiddenLayout<3>>,
    /// The hidden-state layout of a bound function (`[[BoundTargetFunction]]`,
    /// `[[BoundThis]]`, `[[BoundArguments]]`), learned likewise.
    pub(crate) bound_fn_layout: Option<hidden_layout::HiddenLayout<3>>,
    /// The hidden-state layouts of an iterator helper (`nbvm::iter_helper`):
    /// a `map`/`filter` one (with its callback) and a `take`/`drop` one,
    /// learned from the first stepped there once its running mark exists.
    pub(crate) iter_helper_fn_layout: Option<hidden_layout::HiddenLayout<7>>,
    pub(crate) iter_helper_lim_layout: Option<hidden_layout::HiddenLayout<6>>,
    /// Shared prototype-chain lookup memos (see
    /// `builtins_fast::shared_chain_lookup`), one per fixed lookup site.
    chain_lookups: core::cell::RefCell<alloc::vec::Vec<builtins_fast::ChainKeyCache>>,
    /// Logical `length` of an array set past its dense backing store (a valid
    /// uint32 length beyond [`Limits::max_array_len`], or one the dense store
    /// would mostly hold holes for, see [`SparseLen`]). The dense `Vec` storage
    /// is not grown that far; instead the spec-visible `length` is recorded here
    /// so `arr.length` and a `length` descriptor report it, and the elements past
    /// the dense store live in the auxiliary object. Cleared once `length` is set
    /// back within the dense store. Same non-GC-root caveat as `aux_props`.
    sparse_array_lengths: alloc::collections::BTreeMap<u64, SparseLen>,
    /// The default prototype (`Object.prototype`) installed on objects created by
    /// [`new_object`](Realm::new_object) once the global environment is set up. A
    /// `None`-proto object (`Object.create(null)`) opts out explicitly.
    default_object_proto: Option<Handle>,
    /// The main realm's `default_object_proto` as it last ran with it, kept
    /// when another realm is entered: the `[[Prototype]]` of the `prototype`
    /// object a main-realm closure that owes it gets when it is made while
    /// another realm runs ([`materialize_owing`](Realm::materialize_owing)),
    /// so entering a realm need not make every owed one first.
    main_object_proto: Option<Handle>,
    /// Explicit `[[Prototype]]` links for callable cells that have no inline
    /// object part (natives, bound natives) — e.g. each typed-array constructor's
    /// prototype is the shared `%TypedArray%` intrinsic. Keyed by handle; same
    /// non-GC-root, GC-quiescent caveat as `aux_props`.
    native_protos: handle_map::HandleKeyedMap<Handle>,
    /// Callable cells whose `[[Prototype]]` was explicitly set to `null`
    /// (`Object.setPrototypeOf(fn, null)`), distinguishing them from the default
    /// (which resolves to `%Function.prototype%`). Same non-GC-root caveat.
    callable_null_protos: alloc::collections::BTreeSet<u64>,
    /// The `[[Prototype]]` of a VM closure ([`Cell::VmFunction`]) that carries
    /// no `native_protos` entry: the main realm's `%Function.prototype%`,
    /// recorded by the first [`link_vm_fn_proto`](Realm::link_vm_fn_proto) of a
    /// single-realm run so that creating a closure does not insert a side-table
    /// entry. Closures made once other realms exist are always stamped.
    vm_fn_default_proto: Option<Handle>,
    /// The `[[Prototype]]` of a RegExp cell that carries no `native_protos`
    /// entry: the main realm's `%RegExp.prototype%`, recorded by the first
    /// [`link_regexp_proto`](Realm::link_regexp_proto) of a single-realm run,
    /// so that evaluating a regex literal inserts no side-table entry.
    regexp_default_proto: Option<Handle>,
    /// Set by the host once a regex literal it made in a single-realm run
    /// took [`regexp_default_proto`](Realm::regexp_default_proto) as its
    /// `[[Prototype]]` (the main realm's `%RegExp.prototype%`, fixed for the
    /// run): from then on, while the run stays single-realm, a literal is
    /// made by [`new_regexp_literal`](Realm::new_regexp_literal) without the
    /// host — linking it would change nothing.
    regexp_literal_plain: bool,
    /// The source and flags of the last RegExp `new_regexp` made, shared with
    /// the next one made from the same pair, and the program they compiled
    /// to once known (see `new_regexp`). Holds no heap handle.
    regexp_literal_memo: [Option<RegexpLiteralMemo>; REGEXP_LITERAL_MEMOS],
    /// The entry of `regexp_literal_memo` the next new pair replaces.
    regexp_literal_next: usize,
    /// RegExp cells a lending literal ([`new_regexp_literal`]'s `lend`) may
    /// take instead of a new one: each made by such a literal and handed
    /// back by the one call that read it once that call ran as the
    /// one-step algorithm over a pristine RegExp, which exposes the object
    /// to nothing ([`regexp_lend_return`](Realm::regexp_lend_return)), so
    /// no program holds it. Emptied by every collection and cell swap (a
    /// cell only the dead register of its call held may be swept).
    regexp_lend_pool: [Option<Handle>; REGEXP_LEND_POOL],
    /// A copy of the host's last proof that this realm's
    /// `%RegExp.prototype%` holds the intrinsic protocol (the host's
    /// `RegexpProtoProof`): the prototype, its key epoch, per method of
    /// `exec`, `@@replace`, `@@match`, `@@split` its slot and the value
    /// proved there, and the cell-swap count. Lets the VM recheck the proof
    /// without crossing to the host
    /// ([`regexp_pristine_mirrored`](Realm::regexp_pristine_mirrored)).
    #[cfg_attr(not(all(feature = "jit", jit_native)), allow(dead_code))]
    pub(crate) regexp_proof_mirror: Option<RegexpProofMirror>,
    /// The realm (`running_realm`'s numbering) the mirrored proof was made
    /// in, the only one it serves: a RegExp's protocol is proved there on
    /// that realm's intrinsics, and what the lean paths make is made with
    /// the running realm's.
    #[cfg_attr(not(all(feature = "jit", jit_native)), allow(dead_code))]
    pub(crate) regexp_proof_mirror_realm: u32,
    /// The `[[Prototype]]` of a Promise cell that carries no `native_protos`
    /// entry, as [`regexp_default_proto`](Realm::regexp_default_proto) is a
    /// RegExp's (see [`link_promise_proto`](Realm::link_promise_proto)).
    promise_default_proto: Option<Handle>,
    /// The `Map` (index 0) and `Set` (index 1) constructor of a single-realm
    /// run and its `prototype`, recorded by the first
    /// [`link_collection_proto`](Realm::link_collection_proto): the
    /// `[[Prototype]]` of every collection flagged `default_proto`, so that
    /// `new Map()` inserts no side-table entry (and can be made without the
    /// host, [`new_default_collection`](Realm::new_default_collection)).
    coll_default: [Option<(Handle, Handle)>; 2],
    /// [`hidden_slots`](Realm::hidden_slots)' memos: per caller, the last
    /// layout it read and the slots of its keys there.
    hidden_memo: [Option<HiddenMemo>; HIDDEN_MEMOS],
    /// The `instanceof` right-hand side memo (`realm::inst_memo`).
    inst_memo: inst_memo::InstMemo,
    /// Class tags for *non-object* cells — a derived instance of a native base
    /// (`class S extends Map {}` → a real `Map` cell) records its class here, since
    /// the inline class tag lives only on plain-object cells. Read by
    /// [`class_tag`](Realm::class_tag) so `instanceof Subclass` (the class-chain
    /// walk) recognizes the native-cell instance. Same non-GC-root caveat.
    native_class_tags: alloc::collections::BTreeMap<u64, u32>,
    /// The shared abstract `%TypedArray%` intrinsic constructor (the value
    /// `Object.getPrototypeOf(Int8Array)` returns), installed at global setup.
    typed_array_intrinsic: Option<Handle>,
    /// `%ArrayBuffer.prototype%`, the `[[Prototype]]` of every `ArrayBuffer`
    /// the engine allocates, installed at global setup.
    array_buffer_proto_intrinsic: Option<Handle>,
    /// The realm's `Function.prototype` intrinsic (the default `[[Prototype]]` of
    /// every ordinary/native callable). Installed at global setup; until then a
    /// callable's prototype resolves to `None`. A callable's `[[Prototype]]` can
    /// still be overridden explicitly (`Object.setPrototypeOf(fn, p)`), recorded
    /// in [`native_protos`](Realm::native_protos).
    function_proto_intrinsic: Option<Handle>,
    /// [`function_proto_intrinsic`](Self::function_proto_intrinsic)'s value
    /// bits (`u64::MAX` for none), which compiled code's inline `typeof`
    /// compares an ordinary object with (`%Function.prototype%` is the one
    /// ordinary object without a function marker that is a function).
    jit_function_proto: u64,
    /// The property key (`"\0sym:<id>"`) of `Symbol.hasInstance`, recorded
    /// when `%Function.prototype%[@@hasInstance]` (non-writable,
    /// non-configurable) is installed, so the VM can tell that a function
    /// inherits it there (see [`Realm::inherits_default_has_instance`]).
    has_instance_key: Option<alloc::string::String>,
    /// The property key (`"\0sym:<id>"`) of `Symbol.toPrimitive`, recorded
    /// at global setup, through which the VM's own ToPrimitive of an
    /// ordinary object looks the method up (`nbvm::to_prim`).
    to_primitive_key: Option<alloc::string::String>,
    /// Per bytecode-VM function id: its `name` (a string handle) and `length`,
    /// from which a VM closure's own `name`/`length` data properties are
    /// synthesized (no per-closure storage; see [`Realm::vm_fn_meta_value`]).
    vm_fn_meta: Vec<(Handle, u32)>,
    /// How many `vm_fn_meta` entries were there at the last collection: their
    /// names are old, so a minor collection roots only the entries after
    /// them (rooting all made every minor collection cost as much as the
    /// number of functions ever compiled).
    vm_fn_meta_old: usize,
    /// The source text of each VM function id (`Function.prototype.toString`),
    /// parallel to `vm_fn_meta`.
    vm_fn_source: Vec<Option<crate::nbvm::FnSource>>,
    /// The source positions and script origin of each VM function id (stack
    /// traces), parallel to `vm_fn_meta`.
    pub(crate) vm_fn_pos: Vec<crate::nbvm::stack_trace::FnDebug>,
    /// The positions of the eval code bodies running (they take no function
    /// id), innermost last: a frame record with [`FrameRec::EVAL`] names the
    /// entry at its own depth among them.
    pub(crate) vm_eval_pos: Vec<crate::nbvm::stack_trace::FnDebug>,
    /// Live bytecode-VM activations across *all* nested VM contexts. A hosted
    /// VM run nests a fresh `Ctx` (call depth 0) for every host→VM call, so
    /// recursion bouncing between the tiers is bounded here, not per context.
    pub vm_total_depth: usize,
    /// [`Self::vm_callee_stack`]'s length (low half, kept by
    /// [`Self::sync_callee_mark`] at every push and truncate), and in the
    /// high half how many of the live activations are compiled ones a
    /// native call entered without a native-call header
    /// (`jit::call_seq::emit_headerless`, which counts them in place). A
    /// native-call header records the whole word, and each realm entry the
    /// high half with its argument start (`vm_callee_args`): an activation
    /// whose recorded count is above its predecessor's has one that no
    /// record shows — strict, so its legacy `f.caller` is `null` — between
    /// them.
    pub vm_mark: u64,
    /// The realm's single `%ThrowTypeError%` intrinsic — the poisoned accessor
    /// shared by `Function.prototype.caller`/`.arguments` and a strict
    /// `arguments` object's `callee`. There is exactly one per realm (ECMA-262
    /// `%ThrowTypeError%`), so all these accessors are the *same* function
    /// object (Test262 checks `SameValue`). Installed at global setup.
    throw_type_error_intrinsic: Option<Handle>,
    /// The realm's `Array.prototype` intrinsic (the default `[[Prototype]]` of a
    /// dense `Cell::Array`, which has no inline object part). So
    /// `Object.getPrototypeOf([])`, `[] instanceof Array`, and `"push" in []`
    /// resolve through the chain. An explicit `Object.setPrototypeOf(arr, p)`
    /// override is recorded in [`native_protos`](Realm::native_protos) /
    /// [`callable_null_protos`](Realm::callable_null_protos).
    array_proto_intrinsic: Option<Handle>,
    /// The **first** realm's `%Array.prototype%` — the one installed by the very
    /// first `install_globals` on this heap, never replaced when
    /// [`restore_intrinsics`](Realm::restore_intrinsics) swaps
    /// [`array_proto_intrinsic`](Realm::array_proto_intrinsic) to another realm's.
    ///
    /// A dense array carries no inline `[[Prototype]]`, so `object_proto` has to
    /// *derive* it. Deriving it from the live `array_proto_intrinsic` makes an
    /// array's prototype depend on which realm happens to be running when it is
    /// asked — so `$262.createRealm().global.eval("[1,2]")` reported the *main*
    /// realm's `%Array.prototype%`. Instead the derived default is this fixed
    /// first-realm prototype, and [`new_array`](Realm::new_array) stamps an
    /// explicit `native_protos` entry on any array allocated while some *other*
    /// realm's intrinsics are active. Costs one `Option<Handle>` compare per array
    /// allocation and nothing at all until a second realm exists.
    root_array_proto: Option<Handle>,
    /// The array-iteration intrinsics the bytecode VM checks before iterating a
    /// plain array by index (see [`VmArrayIterIntrinsics`]).
    vm_array_iter: VmArrayIterIntrinsics,
    /// The VM's stamped memo of the array-iteration lookups (see
    /// [`builtins_fast::ArrayIterMemo`]).
    pub(crate) array_iter_memo: builtins_fast::ArrayIterMemo,
    /// The memo of the default-`ArraySpeciesCreate` proof (see
    /// [`builtins_fast::ArraySpeciesMemo`]).
    pub(crate) species_memo: Option<alloc::boxed::Box<builtins_fast::ArraySpeciesMemo>>,
    /// The memo's validated open, flat for compiled code (see
    /// [`builtins_fast::ArrayIterJit`]).
    pub(crate) array_iter_jit: builtins_fast::ArrayIterJit,
    /// Per realm not running (`running_realm`'s numbering), the
    /// [`array_iter_jit`](Self::array_iter_jit) it left.
    array_iter_jits: Vec<builtins_fast::ArrayIterJit>,
    /// `%Promise.prototype%` — the `[[Prototype]]` of every engine-created promise.
    /// Captured at install time so an engine-internal promise (dynamic `import()`,
    /// an async function's result, a microtask reaction) never picks up a *tampered*
    /// global `Promise` binding.
    promise_proto_intrinsic: Option<Handle>,
    /// The realm's `Symbol.prototype` intrinsic (the `[[Prototype]]` of a Symbol
    /// primitive `Cell::Symbol`, which has no inline object part). So
    /// `Object.getPrototypeOf(Symbol())` resolves to `Symbol.prototype`. Symbol
    /// primitives are immutable, so this is never overridden per-instance.
    symbol_proto_intrinsic: Option<Handle>,
    /// `%String.prototype%` — the `[[Prototype]]` a String *primitive* cell
    /// exposes, so an inherited property added to `String.prototype` is visible
    /// through `"str".foo` (GetV boxes the primitive, but the engine reads the
    /// primitive cell directly).
    pub(crate) string_proto_intrinsic: Option<Handle>,
    /// The realm's `%BigInt.prototype%` intrinsic — the `[[Prototype]]` of
    /// every `Cell::BigInt` primitive (BigInt primitives are immutable).
    bigint_proto_intrinsic: Option<Handle>,
    /// The realm's `%Number.prototype%` and `%Boolean.prototype%` intrinsics —
    /// where a method lookup on a Number / Boolean primitive starts (GetV
    /// boxes the primitive; a lookup needs only the box's `[[Prototype]]`).
    number_proto_intrinsic: Option<Handle>,
    boolean_proto_intrinsic: Option<Handle>,
    /// The lazily-materialized `.prototype` objects of the `Intl` service
    /// constructors (`Intl.NumberFormat`, `Intl.Collator`, …, `Intl.Locale`,
    /// `Intl.DurationFormat`), keyed by the constructor's native dispatch id. Each
    /// holds the service's branded methods/accessors and is the `[[Prototype]]` of
    /// every instance that service creates. Same id-keyed, GC-quiescent caveat as
    /// `fn_protos`; also kept alive as GC roots in `gc_side_table_values` (and
    /// reachable through the constructor's `prototype` data property).
    intl_protos: alloc::collections::BTreeMap<u16, Handle>,
    /// Host-held **persistent handles** (`ROADMAP.md` §4.0 handle scope): values an
    /// embedder pins across engine calls. Each slot is a GC root (so the value
    /// survives collection) and is forwarded on compaction (so the handle stays
    /// valid when the moving collector relocates it). The host holds only the slot
    /// index — never a raw `Handle` that compaction would invalidate. `None` slots
    /// are freed indices, reused by the next `persist`.
    host_persistent: Vec<Option<NanBox>>,
    /// The `None` slots of `host_persistent` (a stack, so `persist` reuses one
    /// in O(1) rather than scanning the table for it).
    host_persistent_free: Vec<u32>,
    /// Forward-safety root hook for the generic JIT tier (`JIT_DESIGN.md` §5).
    /// A future allocation-triggered GC that fires while a JIT frame is live would
    /// find its spilled live NanBox temps here (flushed from `nbvm::Ctx::jit_shadow`
    /// at the helper-call safepoint), so they survive a moving collection. **Not
    /// yet load-bearing** — GC never runs mid-execution today, so this stays empty;
    /// it is landed and enumerated in [`gc_side_table_values`](Self::gc_side_table_values)
    /// so the root wiring exists ahead of that phase.
    jit_shadow_roots: Vec<NanBox>,
    /// Host-attached **opaque native state** (`ROADMAP.md` §4.0 host-backed exotic
    /// objects): a `Box<dyn Any>` an embedder wraps onto a JS object (à la N-API
    /// `napi_wrap`), keyed by the object's handle. A **weak** table — it does NOT
    /// root the key, so the object may still be collected; when it is, the entry
    /// (and its boxed state) is dropped during the sweep, running the state's Rust
    /// `Drop` as the finalizer (freeing file handles, sockets, …). Surviving keys
    /// are forwarded on compaction.
    host_native_state: alloc::collections::BTreeMap<u64, alloc::boxed::Box<dyn core::any::Any>>,
    /// The RegExp legacy static match record (Annex B.2.5): updated after every
    /// successful built-in match, read by the `RegExp.$1`..`$9` / `RegExp.input`
    /// / `lastMatch` / … static accessors.
    legacy_regexp: LegacyRegExpState,
    /// Tunable resource limits for work driven in this realm. Defaults to
    /// [`crate::limits::Limits::default`]; override with [`Realm::with_limits`].
    pub limits: crate::limits::Limits,
    /// Host watchdog flag, when the embedder installed one. `None` — the
    /// default — makes every check point a null test on this `Option`.
    /// See [`crate::interrupt`].
    pub interrupt: Option<crate::interrupt::Interrupt>,
    /// Set by the host once a `$262.agent` worker exists: the bytecode VM's
    /// loop back-edges then hand the agents' execution baton over, so a spin
    /// loop waiting on another agent progresses.
    pub agents_active: bool,
    /// Set by the host once a second realm (`$262.createRealm()`, a
    /// `ShadowRealm`) exists: only then can a bytecode-VM function run in a
    /// realm other than the host's current one, so only then does a host call
    /// from VM code check whose realm it runs in.
    pub multi_realm: bool,
    /// Whether the running realm is a created one (not the main realm), or
    /// one being built: follows every swap of the intrinsic slots
    /// ([`restore_intrinsics`](Self::restore_intrinsics)). The single-realm
    /// fast paths — the ones that lean on state only the main realm keeps
    /// (the default `[[Prototype]]`s an unlinked cell reports, recorded
    /// symbol keys, compiled code's memos of built-ins) — run while it is
    /// clear; inside another realm the general paths do. Compiled code tests
    /// this byte (`CallLayout::multi_realm`).
    pub in_created_realm: bool,
    /// The running realm: `0` for the main one, `i + 1` for the host's
    /// created realm `i`, [`Realm::REALM_BUILDING`] while one is built.
    /// A VM function's home realm (`FnProto::tier`'s) is the one its code was
    /// installed in.
    pub running_realm: u32,
    /// Whether a realm is being built ([`Realm::REALM_BUILDING`] runs):
    /// compiled code's call sequences then leave every call to the
    /// interpreter (`CallLayout::calls_off`). A call site holds only a
    /// callee of its body's own realm, so in any other realm they run.
    pub jit_calls_off: bool,
    /// How many realms the host has made (wrapping): compiled loops poll
    /// more often while it moves (`jit_tier::refresh_poll_interval`).
    pub realms_made: u32,
    /// This interpreter's token for the realm-switching epochs
    /// (`crate::object::SwitchEpoch::switch_to`).
    pub(crate) epoch_owner: u64,
    /// Per realm (`running_realm`'s numbering): the intrinsics it last ran
    /// with, as the prototype epoch's realm part knows it — entered with any
    /// other, the epoch counts a change (see
    /// [`restore_intrinsics`](Self::restore_intrinsics)).
    epoch_intrinsics: Vec<Option<RealmIntrinsics>>,
    /// The [`RealmIntrinsics::stamp`] of the intrinsic slots as they stand
    /// (`0`: none minted yet).
    intrinsics_stamp: u32,
    /// Per heap slot: the realm (`running_realm`'s numbering) of the
    /// function there, when a created realm's: `0` for the main realm's (or
    /// no function), [`Realm::FN_REALM_FAR`] for a created realm numbered
    /// past what fits (whose functions `Interp::fn_realm` lists). The record
    /// of every function of a created realm numbered below it: every
    /// collection clears the entries of the slots it freed
    /// ([`Realm::prune_created_fns`]) before a slot can be reused, so an
    /// entry always describes the function at its slot now. One load
    /// answers "is it the running realm's own", and a full collection's
    /// ephemeron step reads which realms have a function marked
    /// ([`gc::LiveSet::created_fns`]).
    created_fns: Vec<u8>,
    /// The slots of [`Realm::created_fns`] noted since the last collection
    /// (the only ones a minor collection may have freed).
    created_fns_young: Vec<u32>,
    /// Per created realm with a tag ([`Realm::realm_tag`]; by
    /// `running_realm`'s numbering): its **default-prototype records**, the
    /// created realm's own counterparts of the main realm's
    /// (`vm_fn_default_proto`, `root_array_proto`, `coll_default`), so that
    /// a closure, array or `Map`/`Set` made there needs no explicit
    /// `[[Prototype]]` link, and compiled code's inline paths serve them
    /// (see [`RealmDefaults`]). Set by the host when the realm is made,
    /// emptied when it is freed: a live closure of it keeps it alive (a
    /// function of it, [`Realm::created_fns`]), and so does a live array or
    /// collection carrying its tag (the edge to its
    /// [`RealmDefaults::keep`] every collection's marking adds), so a
    /// realm's number — and tag — is never reused while one lives.
    realm_defaults: Vec<RealmDefaults>,
    /// The running realm's tag for arrays: what a new dense array's
    /// `[[Prototype]]` record is ([`crate::cell::ArrayElems::proto_tag`]) —
    /// [`ARRAY_PROTO_MAIN`](crate::cell::ARRAY_PROTO_MAIN) in the main realm,
    /// the realm's tag in a created one whose `%Array.prototype%` is its
    /// default record — else [`Realm::TAG_NONE`], which no array carries
    /// (`jit_array_proto_default` is then clear). Compiled code compares an
    /// array's record with it and gives a new array it.
    jit_array_tag: u8,
    /// The running realm's tag for `Map`/`Set`: what a collection made by
    /// its default constructor is flagged with (`Cell::Collection`'s
    /// `default_proto`): [`COLL_PROTO_MAIN`](crate::cell::COLL_PROTO_MAIN)
    /// in the main realm, the realm's tag in a created one, else
    /// [`Realm::TAG_NONE`]. Compiled code's collection paths compare a
    /// receiver's flag with it.
    jit_coll_tag: u8,
    /// Whether the running realm has no default-prototype records (a realm
    /// being built, or one numbered past the tags): compiled code's
    /// collection and array method paths, whose proofs are made on the
    /// running realm's records, then leave every call to the interpreter.
    pub jit_tagless: bool,
    /// The last `Map`/`Set` lookup's hit (`coll_fast`): the collection's
    /// handle bits, the key's bits as passed, and the entry's position, so
    /// the update that follows it (`m.set(k, (m.get(k) || 0) + 1)`) finds
    /// the entry without a probe. Self-validating: used only when that
    /// collection's entry there still holds a key of those very bits (a
    /// collection's keys are distinct, so that entry is the key's).
    pub(crate) coll_hint: (u64, u64, u32),
    /// Some string cell has an auxiliary object or is host-exotic, so a
    /// string's method lookup may not simply start at `%String.prototype%`
    /// (`plain_recv_lookup_start`). Never cleared.
    pub str_special: bool,
    /// Some RegExp cell was given an auxiliary object, an explicit
    /// `[[Prototype]]` or a null one, or swapped with another cell's state, so
    /// a RegExp's plainness is not implied by its kind
    /// (`plain_regexp_default_proto`). Never cleared.
    pub(crate) regexp_special: bool,
    /// Recent `'k' + i` results (`Realm::add_str_int`), allocated on first
    /// use.
    pub(crate) str_int_memo: Option<alloc::boxed::Box<concat_fast::StrIntMemo>>,
    /// Recent joins of two short strings (`Realm::add_str_str`), allocated
    /// on first use.
    pub(crate) str_str_memo: Option<alloc::boxed::Box<concat_fast::StrIntMemo>>,
    /// The callee of each active bytecode-VM activation (`undefined` when the
    /// call site did not know it), innermost last — across nested VM runs, so
    /// eval code and host callbacks see the enclosing activations (the legacy
    /// `fn.caller`). Rooted by the VM's safepoints.
    pub vm_callee_stack: Vec<NanBox>,
    /// The stack-trace records of the live bytecode-VM activations, innermost
    /// last, across nested VM runs (see [`FrameRec`]): what an `Error`
    /// captures as its stack. Their receivers are rooted by every safepoint.
    pub vm_frames: Vec<FrameRec>,
    /// Where the innermost activation is: the call-out site its last call
    /// op noted, encoded as [`FrameRec::site`] (`0`: none noted since it
    /// was entered).
    pub vm_site: u64,
    /// The register window (its address; `0` unknown) of the compiled
    /// activation whose op [`Self::vm_site`] names, noted with it: a stack
    /// trace reads an inlined call's receiver and callee from it.
    pub vm_site_regs: u64,
    /// An engine-thrown error whose innermost frame's position is the op
    /// that throws it (unknown when it was made): the error's raw handle and
    /// the [`Self::vm_frames`] depth of that frame. The frame's unwinding
    /// fills the position in ([`Realm::patch_stack_site`]).
    pub vm_stack_patch: Option<(u64, usize, usize)>,
    /// Per private-name brand id of a private method or accessor: its
    /// class's name and whether it is static, for V8's brand-check message
    /// (`Receiver must be an instance of class P`; bounded, see
    /// `nbvm::private_ops::note_class`).
    pub private_classes: alloc::collections::BTreeMap<u64, (alloc::boxed::Box<str>, bool)>,
    /// The async function (or async generator) a promise job resumed, while
    /// it runs: the [`Self::vm_frames`] index of its record and its frame
    /// cell (or generator), from whose result promise a stack trace follows
    /// the chain of async functions awaiting it (`at async f`). `None`
    /// outside such a job.
    pub vm_resumed: Option<(usize, NanBox)>,
    /// Where the latest value thrown left its first frame: the value's bits
    /// (`0`: none), the function id of that frame's record and its site word
    /// ([`FrameRec::site`]). Kept while the same value propagates — caught
    /// and rethrown by a `finally` included — so the host prints an uncaught
    /// error's source line from where it was first thrown.
    pub vm_throw_at: (u64, u32, u64),
    /// The frame cells of the sync generators whose compiled body runs on
    /// the register file left in its cell (`nbvm::gen_fast`), innermost
    /// last. Compiled code stores into those registers under no write
    /// barrier, so every collection roots their values and re-remembers the
    /// cells ([`Self::root_running_frames`]).
    pub(crate) vm_gen_running: Vec<Handle>,
    /// The frame cells (raw handles) of the sync generators compiled code
    /// resumed natively (`crate::jit::gen_native`), whose compiled body runs
    /// on the register file left in its cell: [`Self::vm_gen_running`]'s
    /// counterpart that emitted code pushes and pops (the first
    /// [`Self::vm_gen_native_n`] entries), rooted the same way.
    pub(crate) vm_gen_native: [u64; GEN_NATIVE_MAX],
    /// How many entries of [`Self::vm_gen_native`] are in use.
    pub(crate) vm_gen_native_n: u64,
    /// What host built-ins hold across a re-entry into JS, and whether a
    /// nested VM run may collect (see [`host_roots`]). Its `vals` are roots
    /// of every collection.
    pub(crate) host_roots: host_roots::HostRoots,
    /// Each [`Self::vm_callee_stack`] activation's arguments, concatenated;
    /// `vm_callee_args[i]` is where activation `i`'s start (`fn.arguments`).
    pub vm_args_buf: Vec<NanBox>,
    /// See [`Self::vm_args_buf`]; each start combined with the high half of
    /// [`Self::vm_mark`] at the activation's entry.
    pub vm_callee_args: Vec<usize>,
    /// Spare bytecode-VM register windows, reused across activations — and
    /// across the nested VM runs of host callbacks, which is why they live
    /// here rather than in a run's context. Each is empty while pooled, so
    /// the pool holds no roots.
    pub vm_reg_pool: Vec<Vec<NanBox>>,
    /// Allocation-pressure trigger: the number of objects that may be allocated
    /// after the last collection before [`maybe_collect`](Realm::maybe_collect)
    /// runs another one. Re-armed after every cycle to
    /// `max(GC_MIN_THRESHOLD, live * GC_GROWTH)`, so a program with a genuinely
    /// large live set collects proportionally rarely instead of thrashing.
    gc_threshold: usize,
    /// A fixed threshold pinned by `KATAAN_GC_THRESHOLD`, which switches off the
    /// growth heuristic. Set it low to make **every** safepoint collect — that is
    /// how the root set is stress-tested against the whole Test262 corpus (paired
    /// with `KATAAN_GC_VERIFY`), where the production threshold would leave most
    /// short tests never collecting at all.
    gc_threshold_pinned: Option<usize>,
    /// Whether allocation-triggered collections are **generational** (a minor
    /// collection of the young objects, and a full one only once the heap has
    /// grown past `gc_major_limit`). On unless `KATAAN_GC_MINOR=0`.
    gc_generational: bool,
    /// The live-object count at which the next allocation-triggered collection
    /// is a full one: `max(GC_MIN_THRESHOLD, live * GC_GROWTH)` past the live
    /// set the last full collection left.
    gc_major_limit: usize,
    /// Allocation-triggered collections run so far (a pinned threshold makes
    /// every fourth one full, so stress runs exercise both kinds).
    gc_cycles: u32,
    /// The current nursery size (allocations between minor collections):
    /// [`GC_NURSERY`], doubled after a minor collection in which much of the
    /// nursery survived (up to [`GC_NURSERY_MAX`]) and halved back once few
    /// do (see [`adapt_nursery`](Self::adapt_nursery)).
    gc_nursery: usize,
    /// External-memory accounting (see
    /// [`adjust_external_memory`](Self::adjust_external_memory)): the bytes
    /// outside the object heap — `ArrayBuffer` backing stores, WebAssembly
    /// linear memories — that the allocation count does not see.
    ext: ExternalMemory,
}

/// The collector's view of memory held outside the object heap (byte stores of
/// `ArrayBuffer`s, linear memories of the WebAssembly store). A collection is
/// scheduled by allocation *count*, so a loop allocating few but large buffers
/// would otherwise grow without bound before the count triggers one; external
/// bytes allocated since the last full collection trigger one too, once they
/// reach the live external bytes that collection left (at least
/// [`GC_EXTERNAL_MIN`]) — so peak external memory stays proportional to the
/// live set.
#[derive(Clone, Default)]
struct ExternalMemory {
    /// External bytes allocated since the last full collection.
    since_gc: usize,
    /// The estimated live external bytes: what the last full collection
    /// counted, plus allocations since, minus reported frees.
    live: usize,
    /// The part of `live` held off the heap (by the WebAssembly store), as
    /// the embedder last reported it ([`Realm::set_external_offheap`]).
    offheap: usize,
    /// Whether any external memory was ever allocated (else the post-collection
    /// recount is skipped).
    seen: bool,
    /// A collection is due because of external pressure, and must be a full
    /// one (old objects may hold the bytes).
    force_major: bool,
    /// The allocation budget until the next external-pressure collection:
    /// the live external bytes the last full collection left, at least
    /// [`GC_EXTERNAL_MIN`] (`0` until the first one: the minimum applies).
    limit: usize,
}

/// The remaining handle-keyed side tables [`Realm::ephemeron_prune`] must sweep,
/// grouped into one struct so that function keeps a sane arity. None of these
/// root anything (their values are plain data, or handles that are already
/// strong roots via [`Realm::gc_roots`]); pruning them is what stops a
/// long-running program from accumulating one dead entry per collected object.
struct PruneTables<'t> {
    fn_source: &'t mut alloc::collections::BTreeMap<u64, alloc::rc::Rc<str>>,
    length_tracking_views: &'t mut alloc::collections::BTreeSet<u64>,
    nonwritable_array_lengths: &'t mut alloc::collections::BTreeSet<u64>,
    sparse_array_lengths: &'t mut alloc::collections::BTreeMap<u64, SparseLen>,
    native_protos: &'t mut handle_map::HandleKeyedMap<Handle>,
    callable_null_protos: &'t mut alloc::collections::BTreeSet<u64>,
    native_class_tags: &'t mut alloc::collections::BTreeMap<u64, u32>,
}

/// The sparse part of an array whose `length` lies past its dense store (see
/// `Realm::sparse_array_lengths`).
///
/// The elements of an array live in its dense `Vec` up to some point and in its
/// auxiliary object (as index-named properties) past it. The dense store never
/// grows over an index the auxiliary object may hold: `floor` is at or below
/// the smallest index ever stored there (`usize::MAX` for none), and a dense
/// growth to a length past it is refused, so the two never overlap.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SparseLen {
    /// The logical `length`.
    len: usize,
    /// No auxiliary-object element lies below this index.
    floor: usize,
}

impl SparseLen {
    const fn new(len: usize) -> Self {
        SparseLen {
            len,
            floor: usize::MAX,
        }
    }
}

/// A dense store may always grow to this many elements (8 MiB of slots); past
/// it, a growth that would leave the store more than half holes is refused (the
/// elements then live sparsely, see [`SparseLen`]), so `a[1e8 - 1] = 1` or
/// `a.length = 1e8` does not allocate 800 MB of holes.
const DENSE_GROW_FREE: usize = 1 << 20;

/// The floor for the allocation-pressure trigger: never collect more often than
/// once per this many allocations, however small the live set is.
const GC_MIN_THRESHOLD: usize = 65_536;

/// The heap-growth factor: after a cycle, allow the live set to grow by this
/// multiple before collecting again.
const GC_GROWTH: usize = 2;

/// The **nursery** size of the generational collector: a minor collection
/// runs once per this many allocations. Small enough that the young objects
/// (and the free slots they reuse) stay in cache between collections; a minor
/// collection's cost is the survivors plus the remembered set, not the heap.
const GC_NURSERY: usize = 16_384;

/// The largest the nursery grows to while most of it keeps surviving (a
/// program building a large structure): a minor collection then marks
/// nearly everything it visits, so collecting less often is pure saving,
/// while a nursery whose objects die young stays at [`GC_NURSERY`], small
/// enough to stay in cache.
const GC_NURSERY_MAX: usize = 262_144;

/// The most vacant slots a collection appends to the slot table for the
/// allocations until the next one (`Heap::reserve_free`): 64 Ki slots, under
/// 5 MiB of table.
const GC_FREE_RESERVE_MAX: usize = 65_536;

/// The most out-of-line storage (array elements, string bytes, in words) the
/// garbage of one nursery may hold for the nursery to grow (16 MiB): the
/// nursery counts objects, and a grown one of large temporary arrays would
/// hold that many more of them between collections.
const GC_NURSERY_GARBAGE_WORDS: usize = 1 << 21;

/// The least external-memory allocation (bytes since the last full
/// collection) that triggers a collection on its own; above it the budget
/// is the live external bytes, so the trigger scales with the live set.
pub const GC_EXTERNAL_MIN: usize = 32 << 20;

/// The mutable state behind the Annex B.2.5 RegExp legacy static accessors
/// (`RegExp.input`/`$_`, `RegExp.lastMatch`/`$&`, `RegExp.lastParen`/`$+`,
/// `RegExp.leftContext`/`` $` ``, `RegExp.rightContext`/`$'`, `RegExp.$1`..`$9`).
///
/// The state is stored **lazily**: the subject's UTF-16 units (shared, so
/// recording costs one refcount bump) plus the match's spans, as the matcher
/// left them. The accessors are what materialize WTF-8 bytes, and they are
/// almost never read — whereas *every* successful match records state, so
/// materializing the subject, both contexts and nine groups eagerly made a
/// global match quadratic in the subject length.
#[derive(Default, Clone)]
pub struct LegacyRegExpState {
    /// The last subject matched against.
    subject: LegacySubject,
    /// The last match's `[start, end)` unit ranges within `subject`: the
    /// whole match, then each capture group (`None` for one that did not
    /// participate). Empty before any match. A one-step `exec` hands its
    /// buffer over in place of a copy ([`Self::swap_spans`]).
    spans: alloc::vec::Vec<Option<(usize, usize)>>,
    /// An explicit `RegExp.input = …` assignment, which overrides the recorded
    /// subject for the `input`/`$_` accessor only.
    input_override: Option<alloc::vec::Vec<u8>>,
}

/// The subject of the last match the legacy record holds: its UTF-16 code
/// units, or — for a subject whose bytes are all ASCII, matched as bytes —
/// the flat string itself (whose byte indices are its unit indices). Either
/// is shared, so recording one is a reference-count bump.
#[derive(Clone)]
pub enum LegacySubject {
    /// The subject's code units.
    Units(alloc::rc::Rc<alloc::vec::Vec<u16>>),
    /// A flat, all-ASCII subject.
    Ascii(Rope),
}

impl Default for LegacySubject {
    fn default() -> Self {
        LegacySubject::Units(alloc::rc::Rc::default())
    }
}

impl LegacySubject {
    /// The subject's length in code units.
    fn len(&self) -> usize {
        match self {
            LegacySubject::Units(u) => u.len(),
            LegacySubject::Ascii(r) => r.len(),
        }
    }
}

impl LegacyRegExpState {
    /// Records a successful match: the subject (shared) and the match's
    /// spans `m` (the whole match, then each group). O(1) in the subject —
    /// no string is built here.
    pub fn record_spans(&mut self, subject: LegacySubject, m: &[Option<(usize, usize)>]) {
        self.subject = subject;
        self.spans.clear();
        self.spans.extend_from_slice(m);
        self.input_override = None;
    }

    /// [`record_spans`](Self::record_spans) of the spans in `spans`, which
    /// are swapped with the record's own buffer instead of copied: `spans`
    /// comes back holding the previous match's (for its holder to reuse).
    pub fn swap_spans(
        &mut self,
        subject: LegacySubject,
        spans: &mut alloc::vec::Vec<Option<(usize, usize)>>,
    ) {
        self.subject = subject;
        core::mem::swap(&mut self.spans, spans);
        if self.input_override.is_some() {
            self.input_override = None;
        }
    }

    /// The whole match's span (`(0, 0)` before any match).
    fn whole(&self) -> (usize, usize) {
        self.spans.first().copied().flatten().unwrap_or_default()
    }

    /// WTF-8 bytes for a unit range of the subject, clamped to its length.
    fn slice(&self, a: usize, b: usize) -> alloc::vec::Vec<u8> {
        let len = self.subject.len();
        let (a, b) = (a.min(len), b.min(len));
        if a >= b {
            return alloc::vec::Vec::new();
        }
        match &self.subject {
            LegacySubject::Units(u) => crate::wtf8::from_utf16(&u[a..b]),
            LegacySubject::Ascii(r) => r
                .as_leaf_bytes()
                .map_or_else(alloc::vec::Vec::new, |bytes| bytes[a..b].to_vec()),
        }
    }

    /// `RegExp.input` / `$_` — the last subject, or the last explicitly assigned value.
    #[must_use]
    pub fn input(&self) -> alloc::vec::Vec<u8> {
        match &self.input_override {
            Some(b) => b.clone(),
            None => self.slice(0, self.subject.len()),
        }
    }

    /// `RegExp.input = …` — overrides the reported subject without disturbing the
    /// recorded match ranges.
    pub fn set_input(&mut self, bytes: alloc::vec::Vec<u8>) {
        self.input_override = Some(bytes);
    }

    /// `RegExp.lastMatch` / `$&`.
    #[must_use]
    pub fn last_match(&self) -> alloc::vec::Vec<u8> {
        let (a, b) = self.whole();
        self.slice(a, b)
    }

    /// `RegExp.lastParen` / `$+` — the last group's capture (empty when it
    /// did not participate, or with no groups), not the last participating
    /// one's.
    #[must_use]
    pub fn last_paren(&self) -> alloc::vec::Vec<u8> {
        match self.spans.as_slice() {
            [_, .., Some((a, b))] => self.slice(*a, *b),
            _ => alloc::vec::Vec::new(),
        }
    }

    /// `RegExp.leftContext` / `` $` `` — the subject before the match.
    #[must_use]
    pub fn left_context(&self) -> alloc::vec::Vec<u8> {
        self.slice(0, self.whole().0)
    }

    /// `RegExp.rightContext` / `$'` — the subject after the match.
    #[must_use]
    pub fn right_context(&self) -> alloc::vec::Vec<u8> {
        self.slice(self.whole().1, self.subject.len())
    }

    /// `RegExp.$n` for `n` in 1..=9; an absent group (or out-of-range `n`) is empty.
    #[must_use]
    pub fn paren(&self, n: usize) -> alloc::vec::Vec<u8> {
        if !(1..=9).contains(&n) {
            return alloc::vec::Vec::new();
        }
        self.spans
            .get(n)
            .copied()
            .flatten()
            .map_or_else(alloc::vec::Vec::new, |(a, b)| self.slice(a, b))
    }
}

/// The intrinsics behind `%Array.prototype%[@@iterator]`, recorded as the host
/// installs them, so the bytecode VM can tell — by identity, with no side
/// effects — that `for (x of arr)` / `[...arr]` / `[a, b] = arr` over a plain
/// array would run only the built-in `%ArrayIteratorPrototype%.next`, and then
/// iterate by index without allocating an iterator or result objects.
#[derive(Clone, Default)]
pub struct VmArrayIterIntrinsics {
    /// Every installed realm's intrinsic `%Array.prototype.values%` (they all
    /// create the same kind of iterator).
    pub values_fns: Vec<Handle>,
    /// `%ArrayIteratorPrototype%`, once created.
    pub iter_proto: Option<Handle>,
    /// Its intrinsic `next` method.
    pub next_fn: Option<Handle>,
    /// The property-storage key of `Symbol.iterator`.
    pub iter_key: Option<alloc::boxed::Box<str>>,
    /// The property-storage key of `Symbol.species`, recorded when the host
    /// installs `get Array[@@species]` (the VM's array higher-order built-ins
    /// use it to recognize the default `ArraySpeciesCreate` without effects).
    pub species_key: Option<alloc::boxed::Box<str>>,
    /// The property-storage key of `Symbol.isConcatSpreadable`, recorded
    /// with [`Self::species_key`] (the VM's `concat` proves its absence).
    pub concat_spreadable_key: Option<alloc::boxed::Box<str>>,
    /// `(prototype, epoch)`: at that prototype epoch, `@@isConcatSpreadable`
    /// was absent along that `%Array.prototype%`'s chain, every link of
    /// which is watched (so any change to their keys moves the epoch).
    pub concat_spread_absent: Option<(u64, u64)>,
    /// `%SetIteratorPrototype%` and `%MapIteratorPrototype%`, once created.
    pub set_iter_proto: Option<Handle>,
    /// See [`Self::set_iter_proto`].
    pub map_iter_proto: Option<Handle>,
    /// `%StringIteratorPrototype%` and its intrinsic `next`, once created
    /// (the VM's by-index string iteration, `nbvm::iter_fast`).
    pub str_iter_proto: Option<Handle>,
    /// See [`Self::str_iter_proto`].
    pub str_next_fn: Option<Handle>,
}

/// A snapshot of a realm's intrinsic prototype pointers (the realm-wide
/// singletons that determine the `[[Prototype]]` of newly-created object/array/
/// symbol/bigint values and the shared `%TypedArray%`). Captured and restored by
/// `$262.createRealm` so a second global environment can be installed on the
/// shared heap without disturbing the original realm's defaults. See
/// [`Realm::intrinsics_snapshot`].
/// A created realm's default-prototype records (see
/// [`Realm::realm_defaults`]): the `[[Prototype]]` of a closure, array or
/// `Map`/`Set` of it that carries no explicit link.
#[derive(Clone, Copy, Default, Debug)]
pub(crate) struct RealmDefaults {
    /// Its `%Function.prototype%`: a closure of it
    /// ([`Realm::created_fns`]).
    fn_proto: Option<Handle>,
    /// Its `%Array.prototype%`: an array carrying its tag.
    array_proto: Option<Handle>,
    /// Its `%Object.prototype%`: the `[[Prototype]]` of the `prototype`
    /// object a closure of it that owes one is given
    /// ([`Realm::defer_vm_fn_prototype`]).
    object_proto: Option<Handle>,
    /// Its `%RegExp.prototype%` and `%Promise.prototype%`: a RegExp noted
    /// as its in the per-slot table ([`Realm::created_fns`], whose entry
    /// keeps it alive as a function's does), a promise carrying its tag
    /// (`PromiseState::realm_tag`).
    regexp_proto: Option<Handle>,
    promise_proto: Option<Handle>,
    /// Its default `Map` (index 0) and `Set` (index 1) constructor and that
    /// constructor's `prototype`, recorded by the first
    /// [`link_collection_proto`](Realm::link_collection_proto) made there
    /// (as `coll_default` is the main realm's): a collection carrying its
    /// tag.
    coll: [Option<(Handle, Handle)>; 2],
    /// What keeps the realm alive while a cell carrying its tag does (the
    /// host's key for it, its global object): the edge such a cell adds to
    /// every collection's marking. `None` for no records.
    keep: Option<Handle>,
}

#[derive(Clone, Copy, Default)]
pub struct RealmIntrinsics {
    /// `%Object.prototype%` — the default `[[Prototype]]` of a plain object.
    pub default_object_proto: Option<Handle>,
    /// `%Array.prototype%` — the default `[[Prototype]]` of a dense array.
    pub array_proto: Option<Handle>,
    /// `%Promise.prototype%` — the `[[Prototype]]` of an engine-created promise.
    pub promise_proto: Option<Handle>,
    /// `%Function.prototype%` — the default `[[Prototype]]` of a callable.
    pub function_proto: Option<Handle>,
    /// `%Symbol.prototype%` — the `[[Prototype]]` of a `Symbol` primitive.
    pub symbol_proto: Option<Handle>,
    /// `%String.prototype%` — the `[[Prototype]]` of a `String` primitive.
    pub string_proto: Option<Handle>,
    /// `%BigInt.prototype%` — the `[[Prototype]]` of a `BigInt` primitive.
    pub bigint_proto: Option<Handle>,
    /// `%Number.prototype%`.
    pub number_proto: Option<Handle>,
    /// `%Boolean.prototype%`.
    pub boolean_proto: Option<Handle>,
    /// The shared abstract `%TypedArray%` intrinsic constructor.
    pub typed_array: Option<Handle>,
    /// `%ArrayBuffer.prototype%`.
    pub array_buffer_proto: Option<Handle>,
    /// The realm's single `%ThrowTypeError%` intrinsic.
    pub throw_type_error: Option<Handle>,
    /// Which realm these are ([`Realm::running_realm`]'s numbering).
    pub realm: u32,
    /// What names these very slots (`0`: nothing known): a snapshot of the
    /// realm's slots carries the stamp the realm minted when they last
    /// changed (every intrinsic-slot setter mints one, from a process-wide
    /// counter), so two snapshots of one stamp hold the same slots, and
    /// [`Realm::restore_intrinsics`] tells the intrinsics a realm last ran
    /// with by the stamp instead of comparing every slot. Not part of
    /// equality.
    pub stamp: u32,
}

impl PartialEq for RealmIntrinsics {
    fn eq(&self, o: &Self) -> bool {
        self.default_object_proto == o.default_object_proto
            && self.array_proto == o.array_proto
            && self.promise_proto == o.promise_proto
            && self.function_proto == o.function_proto
            && self.symbol_proto == o.symbol_proto
            && self.string_proto == o.string_proto
            && self.bigint_proto == o.bigint_proto
            && self.number_proto == o.number_proto
            && self.boolean_proto == o.boolean_proto
            && self.typed_array == o.typed_array
            && self.array_buffer_proto == o.array_buffer_proto
            && self.throw_type_error == o.throw_type_error
            && self.realm == o.realm
    }
}

impl Eq for RealmIntrinsics {}

/// The source of [`RealmIntrinsics::stamp`]s (process-wide, so a stamp
/// names one set of slots whichever realm or interpreter minted it).
static INTRINSICS_STAMPS: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(1);

/// A fresh [`RealmIntrinsics::stamp`] (never `0`).
pub(crate) fn mint_intrinsics_stamp() -> u32 {
    loop {
        let s = INTRINSICS_STAMPS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        if s != 0 {
            return s;
        }
    }
}

impl Default for Realm {
    fn default() -> Self {
        Self::new()
    }
}

impl Realm {
    /// Creates an empty realm with default [`Limits`](crate::limits::Limits).
    #[must_use]
    pub fn new() -> Self {
        Self::with_limits(crate::limits::Limits::default())
    }

    /// Enters a VM activation of function `func` in the stack-trace records
    /// ([`Self::vm_frames`]): the caller's current site is kept in its own
    /// record, and the new one starts with none. Returns what
    /// [`Self::pop_frame`] restores.
    #[inline(always)]
    pub fn push_frame(
        &mut self,
        func: u32,
        flags: u32,
        this: NanBox,
        callee: NanBox,
    ) -> (usize, u64) {
        let site = self.vm_site;
        let mark = self.vm_frames.len();
        if let Some(l) = self.vm_frames.last_mut() {
            l.site = site;
            l.regs = self.vm_site_regs;
        }
        self.vm_frames.push(FrameRec {
            func,
            flags,
            site: 0,
            this,
            callee,
            regs: 0,
        });
        self.vm_site = 0;
        (mark, site)
    }

    /// Enters the activation of the built-in `callee` (with receiver `this`;
    /// `construct`: a `[[Construct]]`) in the stack-trace records, when VM
    /// code is running (a built-in the host calls on its own needs none):
    /// what [`Self::pop_frame`] restores, or `None` when nothing was entered.
    #[inline]
    pub fn push_native_frame(
        &mut self,
        callee: NanBox,
        this: NanBox,
        construct: bool,
    ) -> Option<(usize, u64)> {
        if self.vm_frames.is_empty() {
            return None;
        }
        let flags = FrameRec::NATIVE | if construct { FrameRec::CONSTRUCT } else { 0 };
        Some(self.push_frame(FrameRec::NATIVE_FUNC, flags, this, callee))
    }

    /// Leaves what [`Self::push_native_frame`] entered.
    #[inline]
    pub fn pop_native_frame(&mut self, mark: Option<(usize, u64)>) {
        if let Some(m) = mark {
            self.pop_frame(m);
        }
    }

    /// Leaves the activation [`Self::push_frame`] entered (and any above
    /// it): the caller is innermost again, at the site it called from.
    #[inline(always)]
    pub fn pop_frame(&mut self, (mark, site): (usize, u64)) {
        self.vm_frames.truncate(mark);
        self.vm_site = site;
        self.vm_site_regs = self.vm_frames.last().map_or(0, |f| f.regs);
    }

    /// Fills in the innermost frame position of the engine-thrown error
    /// `thrown` (see [`Self::vm_stack_patch`]) with the site of the op that
    /// throws it, when that op runs in the frame the error was made in: the
    /// stack is captured again from there.
    #[cold]
    pub fn patch_stack_site(&mut self, thrown: NanBox, site: u64) {
        self.patch_thrown(thrown, site, true);
    }

    /// [`Self::patch_stack_site`] for an error whose stack was captured at
    /// the op that throws it (a compiled helper's, which noted its site
    /// first): only its message names the expression at fault.
    #[cold]
    pub fn patch_thrown_message(&mut self, thrown: NanBox, site: u64) {
        self.patch_thrown(thrown, site, false);
    }

    fn patch_thrown(&mut self, thrown: NanBox, site: u64, recapture: bool) {
        let Some((raw, depth, limit)) = self.vm_stack_patch else {
            return;
        };
        if thrown.as_handle() != Some(raw) {
            return;
        }
        if depth != self.vm_frames.len() {
            if depth > self.vm_frames.len() {
                self.vm_stack_patch = None;
            }
            return;
        }
        self.vm_stack_patch = None;
        self.vm_site = site;
        crate::nbvm::msg_hint::fix_message(self, Handle::from_raw(raw), site);
        if limit == 0 || !recapture {
            return;
        }
        if let Some(arr) = crate::nbvm::stack_trace::capture(self, limit, None, None) {
            self.set_hidden_property(
                Handle::from_raw(raw),
                crate::nbexec::ERROR_DATA,
                NanBox::handle(arr.to_raw()),
            );
        }
    }

    /// Notes [`Self::vm_callee_stack`]'s length in [`Self::vm_mark`].
    #[inline]
    pub fn sync_callee_mark(&mut self) {
        self.vm_mark = (self.vm_mark & !0xffff_ffff) | self.vm_callee_stack.len() as u64;
    }

    /// The high half of [`Self::vm_mark`] (the hidden activations' count,
    /// times 2^32), as a realm entry records it with its argument start.
    #[inline]
    #[must_use]
    pub fn callee_hidden(&self) -> usize {
        (self.vm_mark & !0xffff_ffff) as usize
    }

    /// Creates an empty realm with the given resource [`Limits`](crate::limits::Limits).
    #[must_use]
    pub fn with_limits(limits: crate::limits::Limits) -> Self {
        #[cfg_attr(not(feature = "std"), allow(unused_mut))]
        let mut heap = Heap::new();
        // `KATAAN_GC_VERIFY=1` keeps swept objects alive and counts any later use
        // of one, turning an incomplete root set into an observable (and safe)
        // diagnostic; `=panic` aborts on the first such use.
        #[cfg(feature = "std")]
        if let Ok(v) = std::env::var("KATAAN_GC_VERIFY")
            && v != "0"
        {
            heap.enable_gc_verify(v == "panic");
        }
        // `KATAAN_GC_THRESHOLD=<n>` pins the allocation-pressure trigger at `n`
        // objects and disables the growth heuristic (see `gc_threshold_pinned`).
        #[cfg(feature = "std")]
        let pinned: Option<usize> = std::env::var("KATAAN_GC_THRESHOLD")
            .ok()
            .and_then(|v| v.parse().ok());
        #[cfg(not(feature = "std"))]
        let pinned: Option<usize> = None;
        // `KATAAN_GC_MINOR=0` makes every collection a full one.
        #[cfg(feature = "std")]
        let generational = std::env::var("KATAAN_GC_MINOR").map_or(true, |v| v != "0");
        #[cfg(not(feature = "std"))]
        let generational = true;
        Self {
            interrupt: None,
            agents_active: false,
            multi_realm: false,
            in_created_realm: false,
            running_realm: 0,
            jit_calls_off: false,
            realms_made: 0,
            epoch_owner: crate::object::new_epoch_owner(),
            epoch_intrinsics: Vec::new(),
            intrinsics_stamp: 0,
            created_fns: Vec::new(),
            created_fns_young: Vec::new(),
            realm_defaults: Vec::new(),
            jit_array_tag: crate::cell::ARRAY_PROTO_MAIN,
            jit_coll_tag: crate::cell::COLL_PROTO_MAIN,
            jit_tagless: false,
            coll_hint: (u64::MAX, 0, 0),
            str_special: false,
            regexp_special: false,
            str_int_memo: None,
            str_str_memo: None,
            vm_callee_stack: Vec::new(),
            vm_frames: Vec::new(),
            vm_site: 0,
            vm_site_regs: 0,
            vm_stack_patch: None,
            private_classes: alloc::collections::BTreeMap::new(),
            vm_resumed: None,
            vm_throw_at: (0, 0, 0),
            vm_gen_running: Vec::new(),
            vm_gen_native: [0; GEN_NATIVE_MAX],
            vm_gen_native_n: 0,
            host_roots: host_roots::HostRoots::default(),
            vm_args_buf: Vec::new(),
            vm_callee_args: Vec::new(),
            vm_reg_pool: Vec::new(),
            heap,
            root_shape: Shape::root(),
            builtin_fn_shape: None,
            vm_fn_proto_shapes: None,
            hidden_slot_shape: None,
            owed_fn_protos: Vec::new(),
            owed_fn_protos_old: 0,
            weak: weak_coll::WeakState::default(),
            owed_fn_props: None,
            iter_result_shape: None,
            gen_shapes: [None, None],
            args_shapes: alloc::vec::Vec::new(),
            args_cells_attached: false,
            atoms: AtomTable::new(),
            incremental: None,
            jit_marking: false,
            jit_array_proto_default: true,
            jit_vmfn_plain: false,
            jit_vmfn_realm: 0,
            jit_default_proto: crate::object::NO_PROTO,
            next_symbol_id: 1,
            symbols_by_id: alloc::collections::BTreeMap::new(),
            gc_side_log: Vec::new(),
            gc_symbol_log: Vec::new(),
            gc_side_walk_all: false,
            fn_protos: alloc::collections::BTreeMap::new(),
            fn_ctor: alloc::collections::BTreeMap::new(),
            aux_props: handle_map::HandleKeyedMap::new_logged(),
            aux_links: alloc::boxed::Box::new([AuxLink::EMPTY; AUX_LINKS]),
            aux_links_used: false,
            fn_source: alloc::collections::BTreeMap::new(),
            length_tracking_views: alloc::collections::BTreeSet::new(),
            shared_tracking: false,
            host_exotic: alloc::collections::BTreeSet::new(),
            watched_cells: handle_map::HandleKeyedMap::new(),
            frozen_arrays: alloc::collections::BTreeSet::new(),
            sealed_arrays: alloc::collections::BTreeSet::new(),
            non_extensible_arrays: alloc::collections::BTreeSet::new(),
            nonwritable_array_lengths: alloc::collections::BTreeSet::new(),
            proto_index_accessor_dirty: false,
            chain_index_free_memo: None,
            typed_length_memo: core::cell::Cell::new(None),
            typed_len_protos: Vec::new(),
            typed_len_tainted: false,
            jit_typed_len_stamp: 0,
            no_then_stamp: 0,
            regex_subject_units: None,
            unit_strings: alloc::vec::Vec::new(),
            unit_bits: alloc::boxed::Box::new([0; 256]),
            type_name_strings: alloc::vec::Vec::new(),
            unit_cursor: None,
            slice_cursor: None,
            tree_slice: None,
            cell_swaps: 0,
            for_in_cache: None,
            method_names: None,
            key_memo: core::cell::OnceCell::new(),
            sym_memo: core::cell::OnceCell::new(),
            key_memo_entries: core::cell::Cell::new(0),
            key_text: core::cell::OnceCell::new(),
            key_text_entries: core::cell::Cell::new(0),
            #[cfg(feature = "regex")]
            regex_programs: core::cell::RefCell::new(alloc::vec::Vec::new()),
            number_ropes: core::cell::RefCell::new(alloc::vec::Vec::new()),
            literal_ropes: alloc::vec::Vec::new(),
            lit_cells: Vec::new(),
            lit_cells_prune: 16,
            key_ropes: core::cell::RefCell::new(None),
            key_strings: alloc::vec::Vec::new(),
            key_strings_next: 0,
            dict_key_strings: alloc::vec::Vec::new(),
            merge_plans: alloc::vec::Vec::new(),
            rest_plans: alloc::vec::Vec::new(),
            assign_memo: assign_fast::AssignMemo::default(),
            len_cache: None,
            coll_iter_layout: None,
            coll_iter_next: 0,
            coll_iter_shape: 0,
            coll_iter_slots: [0; 2],
            buf_iter_layout: None,
            str_iter_layout: None,
            rsi_layout: None,
            #[cfg(feature = "regex")]
            groups_shapes: alloc::vec::Vec::new(),
            arr_iter_layout: None,
            bound_fn_layout: None,
            iter_helper_fn_layout: None,
            iter_helper_lim_layout: None,
            chain_lookups: core::cell::RefCell::new(alloc::vec::Vec::new()),
            sparse_array_lengths: alloc::collections::BTreeMap::new(),
            default_object_proto: None,
            main_object_proto: None,
            native_protos: handle_map::HandleKeyedMap::new(),
            callable_null_protos: alloc::collections::BTreeSet::new(),
            vm_fn_default_proto: None,
            regexp_default_proto: None,
            regexp_literal_plain: false,
            regexp_literal_memo: [const { None }; REGEXP_LITERAL_MEMOS],
            regexp_literal_next: 0,
            regexp_lend_pool: [None; REGEXP_LEND_POOL],
            regexp_proof_mirror: None,
            regexp_proof_mirror_realm: 0,
            promise_default_proto: None,
            coll_default: [None; 2],
            hidden_memo: [const { None }; HIDDEN_MEMOS],
            inst_memo: inst_memo::InstMemo::default(),
            native_class_tags: alloc::collections::BTreeMap::new(),
            typed_array_intrinsic: None,
            array_buffer_proto_intrinsic: None,
            function_proto_intrinsic: None,
            jit_function_proto: u64::MAX,
            has_instance_key: None,
            to_primitive_key: None,
            vm_fn_meta: Vec::new(),
            vm_fn_meta_old: 0,
            vm_fn_source: Vec::new(),
            vm_fn_pos: Vec::new(),
            vm_eval_pos: Vec::new(),
            vm_total_depth: 0,
            vm_mark: 0,
            throw_type_error_intrinsic: None,
            array_proto_intrinsic: None,
            root_array_proto: None,
            vm_array_iter: VmArrayIterIntrinsics::default(),
            array_iter_memo: builtins_fast::ArrayIterMemo::default(),
            species_memo: None,
            array_iter_jit: builtins_fast::ArrayIterJit::default(),
            array_iter_jits: Vec::new(),
            promise_proto_intrinsic: None,
            symbol_proto_intrinsic: None,
            string_proto_intrinsic: None,
            bigint_proto_intrinsic: None,
            number_proto_intrinsic: None,
            boolean_proto_intrinsic: None,
            intl_protos: alloc::collections::BTreeMap::new(),
            host_persistent: Vec::new(),
            host_persistent_free: Vec::new(),
            jit_shadow_roots: Vec::new(),
            host_native_state: alloc::collections::BTreeMap::new(),
            legacy_regexp: LegacyRegExpState::default(),
            limits,
            gc_threshold: pinned.unwrap_or(if generational {
                GC_NURSERY
            } else {
                GC_MIN_THRESHOLD
            }),
            gc_threshold_pinned: pinned,
            gc_generational: generational,
            gc_major_limit: GC_MIN_THRESHOLD,
            gc_cycles: 0,
            gc_nursery: GC_NURSERY,
            ext: ExternalMemory::default(),
        }
    }

    /// A shared reference to the RegExp legacy static match record (Annex B.2.5).
    #[must_use]
    pub fn legacy_regexp(&self) -> &LegacyRegExpState {
        &self.legacy_regexp
    }

    /// Replaces the RegExp legacy static match record after a successful match.
    pub fn set_legacy_regexp(&mut self, state: LegacyRegExpState) {
        self.legacy_regexp = state;
    }

    /// The RegExp legacy static match record, mutably — recording a match in
    /// place costs no copy of the record.
    pub fn legacy_regexp_mut(&mut self) -> &mut LegacyRegExpState {
        &mut self.legacy_regexp
    }

    /// Links the new VM closure `f` to the running realm's
    /// `%Function.prototype%`. In a single-realm run that is the default every
    /// unlinked closure reports (`vm_fn_default_proto`), so no entry is made;
    /// once other realms exist (or if the running realm's prototype is some
    /// other object) the link is recorded explicitly.
    pub fn link_vm_fn_proto(&mut self, f: Handle) {
        let Some(proto) = self.function_proto_intrinsic else {
            return;
        };
        if self.in_created_realm {
            // A created realm's own default (see `realm_defaults`): the
            // closure is noted as its function, which `object_proto` reads.
            let n = self.running_realm as usize;
            if self.realm_defaults.get(n).and_then(|d| d.fn_proto) == Some(proto) {
                self.note_created_fn(f.to_raw(), n - 1);
                // Compiled code makes the next one itself when the realm
                // byte in the cell is the record (not the per-slot table)
                // and the closure may owe its `prototype`.
                self.jit_vmfn_plain = self.jit_vmfn_realm != 0
                    && usize::from(self.jit_vmfn_realm) == n
                    && self.may_owe_in_created_realm(f);
                return;
            }
        } else {
            match self.vm_fn_default_proto {
                None => {
                    crate::object::bump_proto_epoch();
                    self.vm_fn_default_proto = Some(proto);
                    self.jit_vmfn_plain = true;
                    return;
                }
                Some(p) if p == proto => {
                    self.jit_vmfn_plain = true;
                    return;
                }
                Some(_) => {}
            }
        }
        self.jit_vmfn_plain = false;
        self.set_native_proto(f, proto);
    }

    /// Links the new Promise cell `h` to `proto`, the running realm's
    /// `%Promise.prototype%`, as [`link_regexp_proto`](Self::link_regexp_proto)
    /// links a RegExp: in a single-realm run the first such prototype becomes
    /// the default every unlinked promise reports, so making a promise inserts
    /// no side-table entry.
    #[inline]
    pub fn link_promise_proto(&mut self, h: Handle, proto: Handle) {
        if self.in_created_realm {
            self.link_created_promise_proto(h, proto);
            return;
        }
        if matches!(self.heap.get(h), Some(Cell::Promise(_))) {
            match self.promise_default_proto {
                None => {
                    crate::object::bump_proto_epoch();
                    self.promise_default_proto = Some(proto);
                    return;
                }
                Some(p) if p == proto => return,
                Some(_) => {}
            }
        }
        self.set_native_proto(h, proto);
    }

    /// Links the new RegExp cell `h` to `proto`, the running realm's
    /// `%RegExp.prototype%`: in a single-realm run the first such prototype
    /// becomes the default every unlinked RegExp reports, so no entry is made
    /// for it (as [`link_vm_fn_proto`](Self::link_vm_fn_proto) does for
    /// closures); any other link is recorded explicitly.
    /// [`link_promise_proto`](Self::link_promise_proto) in a created realm:
    /// its own `%Promise.prototype%` is the cell's tag (see
    /// `realm_defaults`), anything else an explicit link.
    #[inline(never)]
    fn link_created_promise_proto(&mut self, h: Handle, proto: Handle) {
        if let Some(t) = self.running_defaults_tag(|d| d.promise_proto == Some(proto))
            && let Some(Cell::Promise(s)) = self.heap.get_mut(h)
        {
            s.realm_tag = t;
            return;
        }
        self.set_native_proto(h, proto);
    }

    pub fn link_regexp_proto(&mut self, h: Handle, proto: Handle) {
        // A created realm's own `%RegExp.prototype%`: the cell carries the
        // realm's tag (see `realm_defaults`).
        if self.in_created_realm {
            if self
                .running_defaults_tag(|d| d.regexp_proto == Some(proto))
                .is_some()
                && matches!(self.heap.get(h), Some(Cell::RegExp { .. }))
            {
                self.note_created_fn(h.to_raw(), self.running_realm as usize - 1);
                return;
            }
        } else if matches!(self.heap.get(h), Some(Cell::RegExp { .. })) {
            match self.regexp_default_proto {
                None => {
                    crate::object::bump_proto_epoch();
                    self.regexp_default_proto = Some(proto);
                    return;
                }
                Some(p) if p == proto => return,
                Some(_) => {}
            }
        }
        self.set_native_proto(h, proto);
    }

    /// Links the new strong Map/Set cell `h`, made by the constructor `ctor`
    /// with `new.target` the constructor itself, to `proto` (that
    /// constructor's `prototype`): in a single-realm run the first such pair
    /// per kind becomes the default ([`coll_default`](Realm::coll_default))
    /// and the cell is flagged to report it, so no side-table entry is made;
    /// any other link is recorded explicitly. (The constructor's `prototype`
    /// is non-writable and non-configurable, so it is that very object for
    /// the constructor's life.)
    pub fn link_collection_proto(&mut self, h: Handle, ctor: Handle, proto: Handle) {
        // (In a created realm, its own records: `realm_defaults`.)
        if let Some(Cell::Collection {
            is_set,
            is_weak: false,
            ..
        }) = self.heap.get(h)
        {
            let is_set = *is_set;
            let tag = self.jit_coll_tag;
            let ok = match self.running_coll_default_mut(is_set) {
                None => false,
                Some(slot @ None) => {
                    *slot = Some((ctor, proto));
                    true
                }
                Some(Some((c, p))) => *c == ctor && *p == proto,
            };
            if ok
                && !self.native_protos.contains_key(&h.to_raw())
                && !self.aux_props.contains_key(&h.to_raw())
                && !self.is_host_exotic(h)
                && let Some(Cell::Collection { default_proto, .. }) = self.heap.get_mut(h)
            {
                *default_proto = tag;
                return;
            }
        }
        self.set_native_proto(h, proto);
    }

    /// Whether `ctor` is the (single) realm's default `Set` constructor (see
    /// [`new_default_collection`](Realm::new_default_collection)).
    #[must_use]
    pub fn is_default_set_ctor(&self, ctor: NanBox) -> bool {
        ctor.as_handle().is_some_and(|c| {
            self.coll_default_of_tag(self.jit_coll_tag, true)
                .is_some_and(|(dc, _)| dc.to_raw() == c)
        })
    }

    /// `new C()` / `new C(undefined)` / `new C(null)` when `C` is the
    /// recorded default `Map` or `Set` constructor
    /// ([`link_collection_proto`](Realm::link_collection_proto)) and
    /// `new.target` is `C` itself: a fresh empty collection linked to the
    /// default — exactly what the constructor makes then (its
    /// `OrdinaryCreateFromConstructor` reads `C.prototype`, which cannot
    /// change, and an absent iterable adds nothing), without the host's
    /// round trip. `None` for anything else.
    pub fn new_default_collection(&mut self, ctor: NanBox, args: &[NanBox]) -> Option<NanBox> {
        if args
            .first()
            .is_some_and(|a| !a.is_undefined() && !a.is_null())
        {
            return None;
        }
        let c = Handle::from_raw(ctor.as_handle()?);
        let tag = self.jit_coll_tag;
        let k = [false, true].into_iter().position(|is_set| {
            self.coll_default_of_tag(tag, is_set)
                .is_some_and(|(dc, _)| dc == c)
        })?;
        let h = self.new_collection(k == 1);
        let tag = self.jit_coll_tag;
        if let Some(Cell::Collection { default_proto, .. }) = self.heap.get_mut(h) {
            *default_proto = tag;
        }
        Some(NanBox::handle(h.to_raw()))
    }

    /// `new Array()` / `new Array(x)` of the (single) realm's intrinsic
    /// `Array` constructor, with `new.target` the constructor itself: the new
    /// array as the interpreter's construct makes it (a number `x` is the
    /// length, the indices holes; anything else the one element), or `None`
    /// when the interpreter must run it (another constructor, more than one
    /// argument, a `$262.createRealm` program, or an invalid length, whose
    /// `RangeError` the interpreter throws). Allocation only: no call, no
    /// throw. `GetPrototypeFromConstructor(Array, %Array.prototype%)` reads
    /// `Array.prototype`, which is non-writable and non-configurable, so the
    /// fresh array's default prototype is always the right one.
    pub fn new_default_array(&mut self, ctor: NanBox, args: &[NanBox]) -> Option<NanBox> {
        if args.len() > 1 {
            return None;
        }
        let c = Handle::from_raw(ctor.as_handle()?);
        if !self.realm_fast_for(c) || self.native_at(c) != Some(crate::nbexec::N_BASE_ARRAY) {
            return None;
        }
        let h = match args.first().and_then(|a| a.as_number()) {
            Some(n) => {
                if n < 0.0 || n > f64::from(u32::MAX) || n != f64::from(n as u32) {
                    return None;
                }
                let len = n as usize;
                if len <= crate::cell::ARRAY_INLINE_CAP {
                    let holes = [NanBox::hole(); crate::cell::ARRAY_INLINE_CAP];
                    self.new_array_from_slice(&holes[..len])
                } else {
                    let h = self.new_array(Vec::new());
                    self.set_array_length(h, len);
                    h
                }
            }
            None => self.new_array_from_slice(args),
        };
        Some(NanBox::handle(h.to_raw()))
    }

    /// Records an explicit `[[Prototype]]` for a callable cell (native / bound
    /// native) that has no inline object part. Read back by
    /// [`object_proto`](Realm::object_proto) so `Object.getPrototypeOf` resolves
    /// the constructor-side chain (e.g. `getPrototypeOf(Int8Array)` →
    /// `%TypedArray%`).
    pub fn set_native_proto(&mut self, handle: Handle, proto: Handle) {
        // An ordinary object (e.g. a Temporal instance, which is now a plain
        // extensible object) stores its `[[Prototype]]` **inline**; `object_proto`
        // reads that inline link and never consults `native_protos` for an object,
        // so the link must be written on the object itself.
        if let Some(obj) = self.heap.get_mut(handle).and_then(Cell::as_object_mut) {
            obj.set_proto(Some(proto));
            self.write_barrier(handle, NanBox::handle(proto.to_raw()));
            return;
        }
        self.cell_link_changed(handle);
        self.note_typed_proto(handle, Some(proto));
        self.clear_collection_default_proto(handle);
        self.native_protos.insert(handle.to_raw(), proto);
        self.gc_side_log.push(handle.to_raw());
        self.mark_array_proto_set(handle);
    }

    /// Keeps the invariant of a collection flagged `default_proto` (no
    /// auxiliary object, not host-exotic: compiled code's inline lookup,
    /// `crate::jit::coll`, reads the flag alone) when `handle` is about to
    /// get either: its default `[[Prototype]]` becomes an explicit link to
    /// that same object. A no-op for any other cell.
    fn coll_default_to_explicit(&mut self, handle: Handle) {
        if let Some(Cell::Collection {
            is_set,
            default_proto: tag @ 1..,
            ..
        }) = self.heap.get(handle)
            && let Some((_, proto)) = self.coll_default_of_tag(*tag, *is_set)
        {
            self.set_native_proto(handle, proto);
        }
    }

    /// An explicit `[[Prototype]]` link for the collection at `handle`
    /// (no-op for any other cell): it no longer has the default one, so a
    /// collection flagged `default_proto` has no `native_protos` entry and
    /// no explicit `null` (`Realm::coll_site_call` relies on this). The
    /// link itself, recorded next, takes precedence in `object_proto` as
    /// it did before.
    fn clear_collection_default_proto(&mut self, handle: Handle) {
        if let Some(Cell::Collection {
            default_proto: d @ 1..,
            ..
        }) = self.heap.get_mut(handle)
        {
            *d = 0;
        }
    }

    /// Records the `[[Prototype]]` `proto` a cell at `handle` is getting,
    /// when it is a typed array: in
    /// [`typed_len_protos`](Realm::typed_len_protos) (a new one retires the
    /// [`jit_typed_len_stamp`](Realm::jit_typed_len_stamp)), or, for `null`
    /// or once the list is full, as the sticky
    /// [`typed_len_tainted`](Realm::typed_len_tainted).
    fn note_typed_proto(&mut self, handle: Handle, proto: Option<Handle>) {
        if self.typed_len_tainted || !matches!(self.heap.get(handle), Some(Cell::TypedArray { .. }))
        {
            return;
        }
        match proto {
            Some(p) if self.typed_len_protos.contains(&p) => {}
            Some(p) if self.typed_len_protos.len() < TYPED_LEN_PROTOS_MAX => {
                self.typed_len_protos.push(p);
                self.jit_typed_len_stamp = 0;
            }
            _ => self.taint_typed_len(),
        }
    }

    /// Turns compiled code's inline typed-array `.length` off for good (see
    /// [`typed_len_tainted`](Realm::typed_len_tainted)).
    fn taint_typed_len(&mut self) {
        self.typed_len_tainted = true;
        self.jit_typed_len_stamp = 0;
    }

    /// Proves, for compiled code's inline typed-array `.length`, that every
    /// typed array's `[[Get]]` of `length` is its `[[ArrayLength]]` slot (what
    /// [`typed_accessor_intact`](Realm::typed_accessor_intact) answers for one
    /// view), and stamps [`jit_typed_len_stamp`](Realm::jit_typed_len_stamp)
    /// with the prototype epoch then: no typed array has own properties
    /// (`typed_len_tainted`), and the chain from each prototype one was ever
    /// given ([`typed_len_protos`](Realm::typed_len_protos)) reaches the
    /// built-in getter through ordinary objects, each of which is watched
    /// ([`JIT_FLAG_WATCHED`](crate::object::JIT_FLAG_WATCHED)) from here on, so
    /// any change to one of them — a `length` defined or deleted, an accessor
    /// redefined, a `[[Prototype]]` set — bumps the epoch past the stamp.
    #[cfg(all(feature = "jit", jit_native))]
    pub(crate) fn jit_typed_len_refresh(&mut self) {
        if self.typed_len_tainted
            || self.typed_len_protos.is_empty()
            || self.jit_typed_len_stamp == crate::object::proto_epoch()
        {
            return;
        }
        for i in 0..self.typed_len_protos.len() {
            let p = self.typed_len_protos[i];
            if self
                .chain_builtin_getter(Some(p), "length", crate::nbexec::N_TYPED_ARRAY_ACCESSOR)
                .is_none()
            {
                self.jit_typed_len_stamp = 0;
                return;
            }
            // Watch the links up to the holder (the walk above proved them
            // ordinary objects).
            let mut cur = Some(p);
            while let Some(c) = cur
                && let Some(o) = self.heap.get_mut(c).and_then(Cell::as_object_mut)
            {
                o.watch();
                if o.accessor("length").is_some() {
                    break;
                }
                cur = o.proto();
            }
        }
        self.jit_typed_len_stamp = crate::object::proto_epoch();
    }

    /// The byte offset, within a `Realm`, of the pointer to its interned
    /// unit strings' `NanBox` bits (`unit_bits`, 256 `u64`s).
    #[cfg(all(feature = "jit", jit_native))]
    #[must_use]
    pub(crate) fn jit_unit_bits_offset() -> usize {
        core::mem::offset_of!(Realm, unit_bits)
    }

    /// The byte offset, within a `Realm`, of `jit_typed_len_stamp` (a `u64`),
    /// which compiled code's inline typed-array `.length` requires equal to
    /// the prototype epoch.
    #[cfg(all(feature = "jit", jit_native))]
    #[must_use]
    pub(crate) fn jit_typed_len_stamp_offset() -> usize {
        core::mem::offset_of!(Realm, jit_typed_len_stamp)
    }

    /// The hook for a change to a non-object cell's `[[Prototype]]` or
    /// auxiliary object: bumps the prototype epoch when a method-site cache
    /// watches the cell (see [`Self::watched_cells`]).
    #[inline]
    fn cell_link_changed(&mut self, handle: Handle) {
        if matches!(self.heap.get(handle), Some(Cell::RegExp { .. })) {
            self.regexp_special = true;
        }
        if self.watched_cells.contains_key(&handle.to_raw()) {
            crate::object::bump_proto_epoch();
        }
    }

    /// Records the shared abstract `%TypedArray%` intrinsic constructor handle.
    pub fn set_typed_array_intrinsic(&mut self, handle: Handle) {
        // (An intrinsic slot changes: see `note_epoch_intrinsics`.)
        self.intrinsic_slot_changed();
        self.typed_array_intrinsic = Some(handle);
    }

    /// Records the realm's `%ArrayBuffer.prototype%` intrinsic.
    pub fn set_array_buffer_proto_intrinsic(&mut self, handle: Handle) {
        // (An intrinsic slot changes: see `note_epoch_intrinsics`.)
        self.intrinsic_slot_changed();
        self.array_buffer_proto_intrinsic = Some(handle);
    }

    /// The realm's `%ArrayBuffer.prototype%` intrinsic, if installed.
    #[must_use]
    pub fn array_buffer_proto_intrinsic(&self) -> Option<Handle> {
        self.array_buffer_proto_intrinsic
    }

    /// Records the realm's `%Function.prototype%` intrinsic — the default
    /// `[[Prototype]]` for every ordinary/native callable.
    pub fn set_function_proto_intrinsic(&mut self, handle: Handle) {
        // A default `[[Prototype]]` changes: retire every validated chain.
        self.intrinsic_slot_changed();
        self.function_proto_intrinsic = Some(handle);
        self.jit_function_proto = NanBox::handle(handle.to_raw()).to_bits();
        self.jit_vmfn_plain = false;
        self.add_jit_flags(handle, crate::object::JIT_FLAG_NO_INLINE_SET);
    }

    /// Records the realm's single `%ThrowTypeError%` intrinsic.
    pub fn set_throw_type_error_intrinsic(&mut self, handle: Handle) {
        // (An intrinsic slot changes: see `note_epoch_intrinsics`.)
        self.intrinsic_slot_changed();
        self.throw_type_error_intrinsic = Some(handle);
    }

    /// The realm's `%ThrowTypeError%` intrinsic, if installed.
    #[must_use]
    pub fn throw_type_error_intrinsic(&self) -> Option<Handle> {
        self.throw_type_error_intrinsic
    }

    /// Records the realm's `%Array.prototype%` intrinsic — the default
    /// `[[Prototype]]` for every dense `Cell::Array`.
    pub fn set_array_proto_intrinsic(&mut self, handle: Handle) {
        // A default `[[Prototype]]` may change: retire every validated chain.
        self.intrinsic_slot_changed();
        self.array_proto_intrinsic = Some(handle);
        self.add_jit_flags(handle, crate::object::JIT_FLAG_NO_INLINE_SET);
        // The first realm installed on this heap fixes the *derived* default for
        // every dense array (see `root_array_proto`); a later
        // `$262.createRealm()` realm's `install_globals` must not move it.
        if self.root_array_proto.is_none() {
            self.root_array_proto = Some(handle);
        }
        self.refresh_array_proto_default();
    }

    /// The realm's `%Array.prototype%` intrinsic, if installed — the default
    /// `[[Prototype]]` of a dense array (used to fast-path element writes: an
    /// array with the default prototype has no inherited index setters/proxy).
    #[must_use]
    pub fn array_proto_intrinsic(&self) -> Option<Handle> {
        self.array_proto_intrinsic
    }

    /// The array-iteration intrinsics recorded for the bytecode VM.
    #[must_use]
    pub fn vm_array_iter(&self) -> &VmArrayIterIntrinsics {
        &self.vm_array_iter
    }

    /// Mutable access to the array-iteration intrinsics (filled by the host
    /// while it installs `Array.prototype` and `%ArrayIteratorPrototype%`).
    pub fn vm_array_iter_mut(&mut self) -> &mut VmArrayIterIntrinsics {
        self.array_iter_memo = builtins_fast::ArrayIterMemo::default();
        self.array_iter_jit = builtins_fast::ArrayIterJit::default();
        self.array_iter_jits.clear();
        &mut self.vm_array_iter
    }

    /// Whether the cell at `handle` is an ordinary object or a dense array —
    /// the cells whose `[[Get]]` of a non-index key is a plain own-property
    /// lookup followed by the prototype (no proxy trap, no exotic hook).
    #[must_use]
    pub fn is_ordinary_get_cell(&self, handle: Handle) -> bool {
        matches!(
            self.heap.get(handle),
            Some(Cell::Object(_) | Cell::Array(_))
        )
    }

    /// Whether `handle` is an ordinary object cell (a [`Cell::Object`]) that
    /// is not a primitive wrapper (whose String-exotic own properties no slot
    /// records).
    #[must_use]
    pub fn is_plain_object(&self, handle: Handle) -> bool {
        matches!(self.heap.get(handle), Some(Cell::Object(o)) if !o.is_prim_wrapper())
    }

    /// Records the realm's `%Promise.prototype%` intrinsic.
    pub fn set_promise_proto_intrinsic(&mut self, handle: Handle) {
        // (An intrinsic slot changes: see `note_epoch_intrinsics`.)
        self.intrinsic_slot_changed();
        self.promise_proto_intrinsic = Some(handle);
    }

    /// The realm's `%Promise.prototype%` intrinsic, if installed.
    #[must_use]
    pub fn promise_proto_intrinsic(&self) -> Option<Handle> {
        self.promise_proto_intrinsic
    }

    /// Snapshots the realm-wide intrinsic prototype pointers that
    /// `crate::nbexec::Interp::install_globals` installs. Used by
    /// `$262.createRealm` to build a second global environment on the shared heap
    /// and then restore the original realm's intrinsics, so ordinary object/array/
    /// symbol/bigint literals created afterward keep their original realm's
    /// prototypes.
    #[must_use]
    pub fn intrinsics_snapshot(&self) -> RealmIntrinsics {
        RealmIntrinsics {
            default_object_proto: self.default_object_proto,
            array_proto: self.array_proto_intrinsic,
            promise_proto: self.promise_proto_intrinsic,
            function_proto: self.function_proto_intrinsic,
            symbol_proto: self.symbol_proto_intrinsic,
            string_proto: self.string_proto_intrinsic,
            bigint_proto: self.bigint_proto_intrinsic,
            number_proto: self.number_proto_intrinsic,
            boolean_proto: self.boolean_proto_intrinsic,
            typed_array: self.typed_array_intrinsic,
            array_buffer_proto: self.array_buffer_proto_intrinsic,
            throw_type_error: self.throw_type_error_intrinsic,
            realm: self.running_realm,
            stamp: self.intrinsics_stamp,
        }
    }

    /// Restores the realm-wide intrinsic prototype pointers captured by
    /// [`intrinsics_snapshot`](Realm::intrinsics_snapshot).
    pub fn restore_intrinsics(&mut self, s: RealmIntrinsics) {
        self.restore_intrinsics_ref(&s);
    }

    /// The stamp of the intrinsic slots as they stand
    /// ([`RealmIntrinsics::stamp`]; `0`: none minted yet).
    #[must_use]
    #[inline]
    pub fn intrinsics_stamp(&self) -> u32 {
        self.intrinsics_stamp
    }

    /// [`restore_intrinsics`](Self::restore_intrinsics) from a record kept
    /// elsewhere (no copy of it made).
    pub fn restore_intrinsics_ref(&mut self, s: &RealmIntrinsics) {
        // The default `[[Prototype]]`s may change: a chain validated in the
        // realm left stays validated for it, not for the one entered.
        let new_intrinsics = self.note_epoch_intrinsics(s);
        if new_intrinsics {
            crate::object::bump_proto_epoch();
        }
        crate::object::proto_epoch_switch(s.realm, self.epoch_owner);
        if self.running_realm == 0 {
            self.main_object_proto = self.default_object_proto;
        }
        self.default_object_proto = s.default_object_proto;
        self.jit_default_proto = s
            .default_object_proto
            .map_or(crate::object::NO_PROTO, Handle::to_raw);
        self.array_proto_intrinsic = s.array_proto;
        // (`jit_array_proto_default` follows in `set_running_realm` below.)
        self.promise_proto_intrinsic = s.promise_proto;
        self.function_proto_intrinsic = s.function_proto;
        self.jit_function_proto = s
            .function_proto
            .map_or(u64::MAX, |h| NanBox::handle(h.to_raw()).to_bits());
        self.jit_vmfn_plain = false;
        // (Flags are never cleared: intrinsics entered before have theirs.)
        if new_intrinsics {
            for h in [s.array_proto, s.function_proto].into_iter().flatten() {
                self.add_jit_flags(h, crate::object::JIT_FLAG_NO_INLINE_SET);
            }
        }
        self.symbol_proto_intrinsic = s.symbol_proto;
        self.string_proto_intrinsic = s.string_proto;
        self.bigint_proto_intrinsic = s.bigint_proto;
        self.number_proto_intrinsic = s.number_proto;
        self.boolean_proto_intrinsic = s.boolean_proto;
        self.typed_array_intrinsic = s.typed_array;
        self.array_buffer_proto_intrinsic = s.array_buffer_proto;
        self.throw_type_error_intrinsic = s.throw_type_error;
        self.intrinsics_stamp = s.stamp;
        self.set_running_realm(s.realm);
    }

    /// Records `s` as the intrinsics its realm runs with (see
    /// [`Realm::epoch_intrinsics`]): whether that differs from the record,
    /// so that a stamp of the prototype epoch's realm part may describe other
    /// intrinsics. (A realm being built, numbered past the records, always
    /// differs. Every setter of an intrinsic slot counts a change, so the
    /// intrinsics a realm runs with never change unseen.)
    fn note_epoch_intrinsics(&mut self, s: &RealmIntrinsics) -> bool {
        let i = s.realm as usize;
        if s.realm == Self::REALM_BUILDING {
            return true;
        }
        if i >= self.epoch_intrinsics.len() {
            self.epoch_intrinsics.resize(i + 1, None);
        }
        let rec = &mut self.epoch_intrinsics[i];
        // (By the stamp when both carry the same: the same slots.)
        if let Some(r) = rec
            && ((s.stamp != 0 && r.stamp == s.stamp) || *r == *s)
        {
            r.stamp = s.stamp;
            return false;
        }
        *rec = Some(*s);
        true
    }

    /// An intrinsic slot changes: every validated chain retired, and the
    /// slots named by a fresh [`RealmIntrinsics::stamp`].
    fn intrinsic_slot_changed(&mut self) {
        crate::object::bump_proto_epoch();
        self.intrinsics_stamp = mint_intrinsics_stamp();
    }

    /// [`Realm::running_realm`] while a realm is being built (its
    /// `install_globals`): a created realm's, but no realm's index.
    pub const REALM_BUILDING: u32 = u32::MAX;

    /// Makes `realm` ([`Realm::running_realm`]'s numbering) the running one.
    pub fn set_running_realm(&mut self, realm: u32) {
        // The array-iteration open published to compiled code describes
        // the running realm's arrays (those carrying its tag): each realm
        // keeps its own, put back when it runs again (its stamp, the
        // prototype epoch, says whether it still holds).
        if realm != self.running_realm {
            self.swap_array_iter_jit(realm);
            self.jit_vmfn_plain = false;
        }
        self.running_realm = realm;
        self.in_created_realm = realm != 0;
        self.jit_calls_off = realm == Self::REALM_BUILDING;
        self.refresh_realm_tags();
    }

    /// [`set_running_realm`](Self::set_running_realm)'s keeping of the
    /// realm left's [`array_iter_jit`](Self::array_iter_jit) and putting
    /// back the one `realm` left (an empty one is kept by no entry: a
    /// switch between realms that publish none copies nothing).
    #[inline]
    fn swap_array_iter_jit(&mut self, realm: u32) {
        const EMPTY: u64 = u64::MAX;
        let out = self.running_realm as usize;
        if out != Self::REALM_BUILDING as usize
            && (self.array_iter_jit.stamp != EMPTY || out < self.array_iter_jits.len())
        {
            if out >= self.array_iter_jits.len() {
                self.array_iter_jits
                    .resize(out + 1, builtins_fast::ArrayIterJit::default());
            }
            self.array_iter_jits[out] = self.array_iter_jit;
        }
        match self.array_iter_jits.get(realm as usize) {
            Some(j) => self.array_iter_jit = *j,
            None if self.array_iter_jit.stamp != EMPTY => {
                self.array_iter_jit = builtins_fast::ArrayIterJit::default();
            }
            None => {}
        }
    }

    /// Notes that the function at `raw` (a handle's raw bits) belongs to a
    /// created realm (see [`Realm::created_fns`]).
    ///
    /// A closure of a realm with default-prototype records
    /// ([`Realm::realm_defaults`]) carries its realm in its cell instead
    /// (`Cell::VmFunction::realm`): no table entry, nothing for the
    /// collections to prune, and a byte compiled code writes too.
    #[inline]
    pub fn note_created_fn(&mut self, raw: u64, idx: usize) {
        let i = (raw & 0xffff_ffff) as usize;
        let n = Self::fn_realm_byte(idx);
        let cell_ok = self
            .realm_defaults
            .get(usize::from(n))
            .is_some_and(|d| d.keep.is_some());
        let h = Handle::from_raw(raw);
        if matches!(self.heap.peek(h), Some(Cell::VmFunction { .. }))
            && let Some(Cell::VmFunction { realm, .. }) = self.heap.get_mut(h)
        {
            if cell_ok {
                *realm = n;
                if let Some(b) = self.created_fns.get_mut(i) {
                    // (The slot stays in the young list, if there: a
                    // cleared entry prunes as a no-op.)
                    *b = 0;
                }
                return;
            }
            *realm = 0;
        }
        if i >= self.created_fns.len() {
            self.created_fns.resize(i + 1, 0);
        }
        if self.created_fns[i] == 0 {
            self.created_fns_young.push(i as u32);
        }
        self.created_fns[i] = n;
    }

    /// Records the default-prototype records of created realm `realm`
    /// (`running_realm`'s numbering) — its `%Function.prototype%`,
    /// `%Array.prototype%`, `%Object.prototype%`, and `keep`, the object whose marking keeps it
    /// alive (see [`RealmDefaults`]) — or, with `None`, forgets them (the
    /// realm was freed). A realm numbered past the tags keeps explicit
    /// links.
    pub fn set_realm_defaults(
        &mut self,
        realm: usize,
        recs: Option<(Handle, Handle, Handle, Handle)>,
    ) {
        // (A realm made or freed: no array-iteration open it published
        // before is its own any more.)
        if let Some(j) = self.array_iter_jits.get_mut(realm) {
            *j = builtins_fast::ArrayIterJit::default();
        }
        if Self::realm_tag(realm).is_none() {
            return;
        }
        if realm >= self.realm_defaults.len() {
            if recs.is_none() {
                return;
            }
            self.realm_defaults
                .resize(realm + 1, RealmDefaults::default());
        }
        self.realm_defaults[realm] =
            recs.map_or_else(RealmDefaults::default, |(f, a, o, k)| RealmDefaults {
                fn_proto: Some(f),
                array_proto: Some(a),
                object_proto: Some(o),
                coll: [None; 2],
                keep: Some(k),
                ..RealmDefaults::default()
            });
        while self.realm_defaults.last().is_some_and(|d| d.keep.is_none()) {
            self.realm_defaults.pop();
        }
        if self.in_created_realm {
            self.jit_vmfn_plain = false;
        }
        self.refresh_realm_tags();
    }

    /// The running created realm's tag when it has default-prototype
    /// records that `ok` accepts (see [`Realm::realm_defaults`]).
    fn running_defaults_tag(&self, ok: impl Fn(&RealmDefaults) -> bool) -> Option<u8> {
        let n = self.running_realm as usize;
        let t = Self::realm_tag(n)?;
        self.realm_defaults
            .get(n)
            .filter(|d| d.keep.is_some() && ok(d))
            .map(|_| t)
    }

    /// Records created realm `realm`'s `%RegExp.prototype%` and
    /// `%Promise.prototype%` (see [`RealmDefaults`]), once its other
    /// records are ([`set_realm_defaults`](Self::set_realm_defaults)).
    pub fn set_realm_regexp_promise_protos(
        &mut self,
        realm: usize,
        regexp: Option<Handle>,
        promise: Option<Handle>,
    ) {
        if let Some(d) = self.realm_defaults.get_mut(realm)
            && d.keep.is_some()
        {
            d.regexp_proto = regexp;
            d.promise_proto = promise;
        }
    }

    /// The default `%RegExp.prototype%` of the RegExp `h` noted as a
    /// created realm's in the per-slot table (see `link_regexp_proto`).
    #[inline]
    pub(crate) fn created_regexp_default(&self, h: Handle) -> Option<Handle> {
        match self.fn_realm_no(h) {
            0 | Self::FN_REALM_FAR => None,
            n => self.realm_defaults.get(usize::from(n))?.regexp_proto,
        }
    }

    /// The `%RegExp.prototype%` a RegExp made now in the running realm
    /// reports by its per-slot entry, with that realm's tag: a created
    /// realm's own record. `None` in the main realm or a realm without
    /// records.
    pub(crate) fn running_regexp_default(&self) -> Option<(u8, Handle)> {
        if !self.in_created_realm {
            return None;
        }
        let n = self.running_realm as usize;
        let t = Self::realm_tag(n)?;
        let d = self.realm_defaults.get(n).filter(|d| d.keep.is_some())?;
        Some((t, d.regexp_proto?))
    }

    /// The `%RegExp.prototype%` and `%Promise.prototype%` records of the
    /// created realm of tag `tag` (`realm_defaults`).
    pub(crate) fn tag_regexp_promise_protos(&self, tag: u8) -> (Option<Handle>, Option<Handle>) {
        self.defaults_of_tag(tag)
            .map_or((None, None), |d| (d.regexp_proto, d.promise_proto))
    }

    /// No created realm's tag: the running realm's tags while it has no
    /// default-prototype records (see [`Realm::jit_array_tag`]).
    pub const TAG_NONE: u8 = u8::MAX;

    /// The tag of created realm `realm` (`running_realm`'s numbering): what
    /// an array or collection carrying that realm's default `[[Prototype]]`
    /// records (`realm + 1`, past both the main realm's and the explicit
    /// link's records), or `None` for one numbered past the tags (or the
    /// main realm).
    #[inline]
    #[must_use]
    pub fn realm_tag(realm: usize) -> Option<u8> {
        u8::try_from(realm + 1)
            .ok()
            .filter(|&t| realm != 0 && t < Self::TAG_NONE)
    }

    /// The default-prototype records of the created realm tagged `tag`.
    #[inline]
    fn defaults_of_tag(&self, tag: u8) -> Option<&RealmDefaults> {
        self.realm_defaults.get(usize::from(tag).wrapping_sub(1))
    }

    /// Recomputes the running realm's tags ([`Realm::jit_array_tag`],
    /// [`Realm::jit_coll_tag`], [`Realm::jit_tagless`]) and whether a new
    /// array needs no explicit record (`jit_array_proto_default`).
    fn refresh_realm_tags(&mut self) {
        let realm = self.running_realm as usize;
        if !self.in_created_realm {
            self.set_jit_vmfn_realm(0);
            // The main realm's closures need no record while its
            // `%Function.prototype%` is the recorded default — what the
            // interpreter's `link_vm_fn_proto` would find on its next
            // closure, known now: compiled code makes the main realm's
            // closures inline again right after a call into another realm.
            self.jit_vmfn_plain = self.function_proto_intrinsic.is_some()
                && self.vm_fn_default_proto == self.function_proto_intrinsic;
            self.jit_array_tag = crate::cell::ARRAY_PROTO_MAIN;
            self.jit_coll_tag = crate::cell::COLL_PROTO_MAIN;
            self.jit_tagless = false;
            self.jit_array_proto_default = self
                .array_proto_intrinsic
                .is_none_or(|p| Some(p) == self.root_array_proto);
            return;
        }
        let tag = Self::realm_tag(realm).filter(|_| {
            self.realm_defaults
                .get(realm)
                .is_some_and(|d| d.keep.is_some())
        });
        // (A tag fits, so the number does: `realm < TAG_NONE - 1`.)
        self.set_jit_vmfn_realm(tag.map_or(0, |_| realm as u8));
        match tag {
            Some(t) => {
                let arr_ok = self.array_proto_intrinsic.is_some()
                    && self.realm_defaults[realm].array_proto == self.array_proto_intrinsic;
                self.jit_array_tag = if arr_ok { t } else { Self::TAG_NONE };
                self.jit_array_proto_default = arr_ok;
                self.jit_coll_tag = t;
                self.jit_tagless = false;
            }
            None => {
                self.jit_array_tag = Self::TAG_NONE;
                self.jit_array_proto_default = false;
                self.jit_coll_tag = Self::TAG_NONE;
                self.jit_tagless = true;
            }
        }
    }

    /// Sets [`Realm::jit_vmfn_realm`]; a change clears
    /// [`Realm::jit_vmfn_plain`].
    #[inline]
    fn set_jit_vmfn_realm(&mut self, b: u8) {
        if self.jit_vmfn_realm != b {
            self.jit_vmfn_realm = b;
            self.jit_vmfn_plain = false;
        }
    }

    /// The `[[Prototype]]` a new dense array made now gets with no explicit
    /// record ([`Realm::jit_array_tag`]'s): the first realm's
    /// `%Array.prototype%` in the main realm, a created realm's default
    /// record there. `None` when a new array needs an explicit link.
    #[must_use]
    #[inline]
    pub(crate) fn running_array_default(&self) -> Option<Handle> {
        if !self.in_created_realm {
            return self.root_array_proto;
        }
        if self.jit_array_tag == Self::TAG_NONE {
            return None;
        }
        self.defaults_of_tag(self.jit_array_tag)?.array_proto
    }

    /// The default `[[Prototype]]` an array's record names
    /// ([`crate::cell::ArrayElems::proto_tag`]): the first realm's
    /// `%Array.prototype%`, a created realm's default record, or `None` for
    /// an explicit link (in the side tables).
    #[must_use]
    #[inline]
    pub(crate) fn array_default_of_tag(&self, tag: u8) -> Option<Handle> {
        match tag {
            crate::cell::ARRAY_PROTO_MAIN => self.root_array_proto,
            crate::cell::ARRAY_PROTO_SET => None,
            t => self.defaults_of_tag(t)?.array_proto,
        }
    }

    /// The default `Map` (`is_set` false) or `Set` constructor and its
    /// `prototype` of the collection flag `tag` (`Cell::Collection`'s
    /// `default_proto`).
    #[must_use]
    #[inline]
    pub(crate) fn coll_default_of_tag(&self, tag: u8, is_set: bool) -> Option<(Handle, Handle)> {
        match tag {
            0 => None,
            crate::cell::COLL_PROTO_MAIN => self.coll_default[usize::from(is_set)],
            t => self.defaults_of_tag(t)?.coll[usize::from(is_set)],
        }
    }

    /// The running realm's default `Map`/`Set` record slot for `is_set`
    /// (`None` while it has none: a realm without a tag).
    fn running_coll_default_mut(&mut self, is_set: bool) -> Option<&mut Option<(Handle, Handle)>> {
        let k = usize::from(is_set);
        if !self.in_created_realm {
            return Some(&mut self.coll_default[k]);
        }
        if self.jit_tagless {
            return None;
        }
        let i = self.running_realm as usize;
        Some(&mut self.realm_defaults.get_mut(i)?.coll[k])
    }

    /// The running realm's default `[[Prototype]]` for a `Map`
    /// (`is_set` false) or `Set` made by its default constructor, once
    /// recorded.
    #[must_use]
    #[cfg_attr(not(all(feature = "jit", jit_native)), allow(dead_code))]
    pub(crate) fn running_coll_default(&self, is_set: bool) -> Option<Handle> {
        self.coll_default_of_tag(self.jit_coll_tag, is_set)
            .map(|(_, p)| p)
    }

    /// The marking edge a cell carrying a created realm's tag adds: that
    /// realm's [`RealmDefaults::keep`] (see [`Realm::realm_defaults`]).
    /// (A collection adds its default record too, which the realm's
    /// global object need not reach any more.)
    #[inline(never)]
    fn realm_keep_edge(defaults: &[RealmDefaults], cell: &Cell, out: &mut Vec<Handle>) {
        let (tag, coll) = match cell {
            Cell::Array(a) => (a.proto_tag(), None),
            Cell::Collection {
                default_proto,
                is_set,
                ..
            } => (*default_proto, Some(*is_set)),
            // (Its tag is a created realm's alone: `0` is none.)
            Cell::Promise(s) => (s.realm_tag, None),
            // (Its realm byte is the realm's number, its tag less one.)
            Cell::VmFunction { realm, .. } => (realm.wrapping_add(1), None),
            _ => return,
        };
        if tag > crate::cell::ARRAY_PROTO_SET
            && let Some(d) = defaults.get(usize::from(tag) - 1)
        {
            out.extend(d.keep);
            if let Some((c, p)) = coll.and_then(|k| d.coll[usize::from(k)]) {
                out.extend([c, p]);
            }
        }
    }

    /// The extra marking edges of `cell` its own trace does not report:
    /// the symbols it uses as keys, and the realm a created realm's tag on
    /// it names ([`Self::realm_keep_edge`]).
    #[inline(always)]
    fn scan_edges(
        symbols_by_id: &alloc::collections::BTreeMap<u64, Handle>,
        defaults: &[RealmDefaults],
        cell: &Cell,
        out: &mut Vec<Handle>,
    ) {
        if !defaults.is_empty()
            && matches!(
                cell,
                Cell::Array(_)
                    | Cell::Collection { .. }
                    | Cell::Promise(_)
                    | Cell::VmFunction { realm: 1.., .. }
            )
        {
            Self::realm_keep_edge(defaults, cell, out);
        }
        Self::symbol_key_edges(symbols_by_id, cell, out);
    }

    /// [`Realm::created_fns`]'s entry for a function of created realm
    /// `idx` (`created_realms`' numbering).
    #[inline]
    #[must_use]
    pub fn fn_realm_byte(idx: usize) -> u8 {
        u8::try_from(idx + 1)
            .ok()
            .filter(|&n| n < Self::FN_REALM_FAR)
            .unwrap_or(Self::FN_REALM_FAR)
    }

    /// After a collection swept: clears the [`Realm::created_fns`] entries
    /// of the slots it freed — for a minor one only those noted since the
    /// last collection can be (`created_fns_young`), for a full one any (a
    /// full collection that clears them against its marks first calls it as
    /// a minor one, which then finds nothing more).
    fn prune_created_fns(&mut self, full: bool) {
        let heap = &self.heap;
        let fns = &mut self.created_fns;
        if full {
            for (i, b) in fns.iter_mut().enumerate() {
                if *b != 0 && heap.live_handle_at(i as u32).is_none() {
                    *b = 0;
                }
            }
        } else {
            for &i in &self.created_fns_young {
                if heap.live_handle_at(i).is_none()
                    && let Some(b) = fns.get_mut(i as usize)
                {
                    *b = 0;
                }
            }
        }
        self.created_fns_young.clear();
        while fns.last() == Some(&0) {
            fns.pop();
        }
    }

    /// [`Realm::created_fns`]'s mark of a function of a created realm whose
    /// number does not fit (looked up in `Interp::fn_realm`).
    pub const FN_REALM_FAR: u8 = u8::MAX;

    /// The realm of the function `h` by [`Realm::created_fns`]
    /// (`running_realm`'s numbering: `0` the main realm's), or
    /// [`Realm::FN_REALM_FAR`] for a created realm's numbered past it.
    #[inline]
    #[must_use]
    pub fn fn_realm_no(&self, h: Handle) -> u8 {
        let i = (h.to_raw() & 0xffff_ffff) as usize;
        let b = self.created_fns.get(i).copied().unwrap_or(0);
        // A closure's own realm byte (see `note_created_fn`), which only a
        // realm with default-prototype records gives.
        if b != 0 || self.realm_defaults.is_empty() {
            return b;
        }
        match self.heap.peek(h) {
            Some(Cell::VmFunction { realm, .. }) => *realm,
            _ => 0,
        }
    }

    /// Whether `h` may be a function of a created realm (see
    /// [`Realm::created_fns`]): `false` proves it is not.
    #[inline]
    #[must_use]
    pub fn is_created_fn(&self, h: Handle) -> bool {
        self.fn_realm_no(h) != 0
    }

    /// Whether the function `h` is the running realm's own by
    /// [`Realm::created_fns`] (a function cell of the main realm while it
    /// runs, of the running created realm's while that one does): a call of
    /// it switches no realm. (`false` for anything else, a bound function
    /// object or a proxy included.)
    #[inline]
    #[must_use]
    pub fn is_running_realm_fn(&self, h: Handle) -> bool {
        let n = self.fn_realm_no(h);
        n != Self::FN_REALM_FAR && u32::from(n) == self.running_realm
    }

    /// Whether a main-realm fast path may treat the callable `f` as the
    /// running realm's own: the running realm is the main one and `f` is
    /// not a created realm's function. (With one realm, always.)
    #[inline]
    #[must_use]
    pub fn realm_fast_for(&self, f: Handle) -> bool {
        !self.in_created_realm && !self.is_created_fn(f)
    }

    /// Records the realm's `%Symbol.prototype%` intrinsic — the `[[Prototype]]`
    /// for every `Cell::Symbol` primitive.
    pub fn set_symbol_proto_intrinsic(&mut self, handle: Handle) {
        self.intrinsic_slot_changed();
        self.symbol_proto_intrinsic = Some(handle);
    }

    /// Records the realm's `%String.prototype%` intrinsic — the `[[Prototype]]`
    /// for every `Cell::Str` primitive.
    pub fn set_string_proto_intrinsic(&mut self, handle: Handle) {
        self.intrinsic_slot_changed();
        self.string_proto_intrinsic = Some(handle);
    }

    /// Records the realm's `%BigInt.prototype%` intrinsic — the `[[Prototype]]`
    /// for every `Cell::BigInt` primitive.
    pub fn set_bigint_proto_intrinsic(&mut self, handle: Handle) {
        self.intrinsic_slot_changed();
        self.bigint_proto_intrinsic = Some(handle);
    }

    /// Records the realm's `%Number.prototype%` and `%Boolean.prototype%`
    /// intrinsics (see [`Self::primitive_proto`]).
    pub fn set_number_boolean_proto_intrinsics(
        &mut self,
        number: Option<Handle>,
        boolean: Option<Handle>,
    ) {
        // (An intrinsic slot changes: see `note_epoch_intrinsics`.)
        self.intrinsic_slot_changed();
        self.number_proto_intrinsic = number;
        self.boolean_proto_intrinsic = boolean;
    }

    /// The object a property lookup on the primitive `v` starts at — the
    /// `[[Prototype]]` of `ToObject(v)` — without allocating the wrapper:
    /// `%Number.prototype%`, `%Boolean.prototype%`, `%String.prototype%`,
    /// `%Symbol.prototype%` or `%BigInt.prototype%`. `None` for an object, for
    /// `undefined`/`null`, or before the intrinsic is set up.
    #[must_use]
    pub fn primitive_proto(&self, v: NanBox) -> Option<Handle> {
        match v.unpack() {
            crate::nanbox::Unpacked::Number(_) => self.number_proto_intrinsic,
            crate::nanbox::Unpacked::Bool(_) => self.boolean_proto_intrinsic,
            crate::nanbox::Unpacked::Handle(raw) => {
                let h = Handle::from_raw(raw);
                match self.heap.get(h)? {
                    Cell::Symbol { .. } => self.symbol_proto_intrinsic,
                    Cell::BigInt(_) => self.bigint_proto_intrinsic,
                    _ if self.is_string_handle(h) && !self.aux_props.contains_key(&raw) => {
                        self.string_proto_intrinsic
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// The shared abstract `%TypedArray%` intrinsic constructor, if installed.
    #[must_use]
    pub fn typed_array_intrinsic(&self) -> Option<Handle> {
        self.typed_array_intrinsic
    }

    /// Whether `handle` is the realm's `%Function.prototype%` intrinsic. Unlike
    /// every other prototype object, `%Function.prototype%` is itself a callable
    /// function object (its `[[Call]]` accepts any arguments and returns
    /// `undefined`, and `typeof` / `Object.prototype.toString` classify it as a
    /// function) even though it is represented as an ordinary object cell.
    #[must_use]
    pub fn is_function_proto_intrinsic(&self, handle: Handle) -> bool {
        self.function_proto_intrinsic == Some(handle)
    }

    /// Records `key` as `Symbol.hasInstance`'s property key (see
    /// [`has_instance_key`](Realm::has_instance_key)).
    pub(crate) fn set_has_instance_key(&mut self, key: &str) {
        self.has_instance_key = Some(alloc::string::String::from(key));
    }

    /// Records `key` as `Symbol.toPrimitive`'s property key (see
    /// [`to_primitive_key`](Realm::to_primitive_key)).
    pub(crate) fn set_to_primitive_key(&mut self, key: &str) {
        self.to_primitive_key = Some(alloc::string::String::from(key));
    }

    /// `Symbol.toPrimitive`'s property key, once recorded (single-realm
    /// runs only: another realm's objects key on another symbol).
    #[must_use]
    pub(crate) fn to_primitive_key(&self) -> Option<&str> {
        self.to_primitive_key
            .as_deref()
            .filter(|_| !self.in_created_realm)
    }

    /// Whether `f` is a VM function or a built-in function cell
    /// (`Cell::Native`): a function whose own properties are its auxiliary
    /// object's (the synthesized `name` / `length` / `prototype` aside).
    #[must_use]
    pub(crate) fn is_plain_fn_cell(&self, f: Handle) -> bool {
        matches!(
            self.heap.get(f),
            Some(Cell::VmFunction { .. } | Cell::Native(_))
        )
    }

    /// `GetMethod(f, @@hasInstance)` on the VM function `f` when the lookup
    /// runs no code and finds a data property: `f`'s own (in its auxiliary
    /// object), else one of the ordinary chain from its `[[Prototype]]`.
    /// `None` for an accessor, an exotic object on the chain, or a miss.
    #[must_use]
    pub(crate) fn user_has_instance(&self, f: Handle) -> Option<NanBox> {
        let k = self.has_instance_key.as_deref()?;
        if !self.is_vm_function(f) {
            return None;
        }
        // A VM function's Symbol-keyed own property lives in its auxiliary
        // object (the synthesized ones are `name`/`length`/`prototype`).
        if let Some(o) = self
            .aux_props
            .get(&f.to_raw())
            .and_then(|aux| self.heap.get(*aux))
            .and_then(Cell::as_object)
        {
            if o.accessor(k).is_some() {
                return None;
            }
            if let Some(v) = o.get(k) {
                return Some(v);
            }
        }
        match self.ordinary_chain_get(self.object_proto(f)?, k)?.0 {
            ChainHit::Data(v) => Some(v),
            _ => None,
        }
    }

    /// Whether `GetMethod(f, @@hasInstance)` on the VM function (or built-in) `f` is
    /// `%Function.prototype%[@@hasInstance]`: `f` owns no such property and
    /// its `[[Prototype]]` is `%Function.prototype%`, whose own one is
    /// non-writable and non-configurable (installed so at setup) — the
    /// running realm's, in any realm.
    #[must_use]
    pub(crate) fn inherits_default_has_instance(&self, f: Handle) -> bool {
        // (Any realm: `f`'s `[[Prototype]]` is the running realm's
        // `%Function.prototype%`, and every realm keys `@@hasInstance` alike.)
        self.is_plain_fn_cell(f)
            && self
                .object_proto(f)
                .is_some_and(|p| self.is_function_proto_intrinsic(p))
            && self.has_instance_key.as_deref().is_some_and(|k| {
                // `has_own` for a VM function and a symbol key: such a key is
                // only ever an own property of its auxiliary object (the
                // synthesized ones are `name`/`length`/`prototype`).
                !self
                    .aux_props
                    .get(&f.to_raw())
                    .and_then(|aux| self.heap.get(*aux))
                    .and_then(Cell::as_object)
                    .is_some_and(|o| o.contains(k) || o.accessor(k).is_some())
            })
    }

    /// Every live typed-array view whose backing bytes cell is `bytes_handle`.
    /// With the byte-backed view model, views alias their buffer intrinsically, so
    /// the set is recovered by scanning the heap rather than a registry.
    fn views_over(&self, bytes_handle: Handle) -> alloc::vec::Vec<Handle> {
        self.heap
            .live_handles()
            .into_iter()
            .filter(|h| {
                // A whole-heap scan, so `peek`: visiting a slot the collector
                // wanted to free is enumeration, not a use-after-free.
                matches!(
                    self.heap.peek(*h),
                    Some(Cell::TypedArray { buffer, .. }) if *buffer == bytes_handle
                )
            })
            .collect()
    }

    /// Sets the intrinsic `length` of the typed-array view at `handle` (used when a
    /// resizable buffer grows/shrinks, or on detach). No-op for a non-view.
    fn set_typed_length(&mut self, handle: Handle, new_len: usize) {
        // Always called with a handle produced by `views_over`'s heap enumeration,
        // so `peek_mut` (no GC-verification use accounting).
        if let Some(Cell::TypedArray { length, .. }) = self.heap.peek_mut(handle) {
            *length = new_len;
        }
    }

    /// Empties every typed-array view over the buffer at `bytes_handle` (length 0)
    /// — used when the buffer is detached by `ArrayBuffer.prototype.transfer`.
    /// Returns the view handles that were emptied.
    pub fn detach_buffer_views(&mut self, bytes_handle: Handle) -> alloc::vec::Vec<Handle> {
        let views = self.views_over(bytes_handle);
        for v in &views {
            self.set_typed_length(*v, 0);
        }
        views
    }

    /// Resizes the owned byte store at `bytes_handle` to `new_byte_len` (zero-filling
    /// on growth) and re-lengths every typed-array view over it to span the resized
    /// buffer. Element reads/writes already go through the shared bytes, so only each
    /// view's intrinsic `length` needs updating. Used by `ArrayBuffer.prototype.resize`.
    /// Returns `false`, changing nothing, when the store cannot take the new
    /// length (a shared block past the capacity it reserved).
    pub fn resize_buffer(&mut self, bytes_handle: Handle, new_byte_len: usize) -> bool {
        if !self.bytes_resize(bytes_handle, new_byte_len) {
            return false;
        }
        for v in self.views_over(bytes_handle) {
            // `peek`: `v` came out of a heap enumeration, not from a handle the
            // program holds, so a swept-but-retained slot here is not a use.
            let Some((_, off, _, kind)) = self.heap.peek(v).and_then(Cell::as_typed_array) else {
                continue;
            };
            // Only an auto-length-tracking view re-spans the resized buffer. A
            // fixed-length view keeps its intrinsic `length`; whether it currently
            // fits is determined dynamically (see `typed_array_out_of_bounds`), so
            // it becomes out of bounds on shrink and valid again on regrow without
            // losing its declared length.
            if self.length_tracking_views.contains(&v.to_raw()) {
                let size = typed_elem_size(kind);
                let view_len = new_byte_len.saturating_sub(off) / size;
                self.set_typed_length(v, view_len);
            }
        }
        true
    }

    /// Marks the typed-array view at `handle` as auto-length-tracking (created
    /// with no explicit length over a resizable buffer).
    pub fn mark_length_tracking(&mut self, handle: Handle) {
        self.length_tracking_views.insert(handle.to_raw());
        // Over a growable Shared Data Block, other agents grow the buffer
        // too: the view's length is read from the block wherever it is used
        // ([`Realm::typed_view`]); the one in the cell is only the length it
        // last saw, which bounds compiled code's inline element accesses
        // (any index past it takes the helper, which brings the cell up to
        // date) but can no longer be its `.length`.
        if self.typed_over_shared(handle) {
            self.shared_tracking = true;
            if let Some(Cell::TypedArray {
                shared_tracking, ..
            }) = self.heap.get_mut(handle)
            {
                *shared_tracking = true;
            }
        }
        self.gc_side_log.push(handle.to_raw());
    }

    /// Marks `handle` as an object whose properties only the host models (see
    /// [`Realm::is_host_exotic`]).
    pub fn mark_host_exotic(&mut self, handle: Handle) {
        crate::object::bump_proto_epoch();
        self.coll_default_to_explicit(handle);
        if matches!(self.heap.get(handle), Some(Cell::Str(_))) {
            self.str_special = true;
            self.str_int_memo = None;
            self.str_str_memo = None;
        }
        self.host_exotic.insert(handle.to_raw());
        // (An array's element reads test its side bits, not the set; its
        // named ones find no link.)
        if let Some(Cell::Array(a)) = self.heap.get_mut(handle) {
            a.mark_host_indices();
        }
        self.aux_links_clear(Some([handle, handle]));
        self.add_jit_flags(
            handle,
            crate::object::JIT_FLAG_EXOTIC | crate::object::JIT_FLAG_NO_INLINE_SET,
        );
    }

    /// See [`Object::init_hidden_dictionary`](crate::object::Object::init_hidden_dictionary)
    /// (`false` for any other cell).
    pub fn init_hidden_dictionary(&mut self, handle: Handle, entries: &[(&str, NanBox)]) -> bool {
        let Some(o) = self.heap.get_mut(handle).and_then(Cell::as_object_mut) else {
            return false;
        };
        if !o.init_hidden_dictionary(entries) {
            return false;
        }
        for (_, value) in entries {
            self.write_barrier(handle, *value);
        }
        true
    }

    /// Sets [`Object::jit_flags`](crate::object::Object::jit_flags) bits on the
    /// object at `handle` (a no-op for any other cell): compiled code then
    /// leaves its property reads ([`JIT_FLAG_EXOTIC`](crate::object::JIT_FLAG_EXOTIC))
    /// or writes ([`JIT_FLAG_NO_INLINE_SET`](crate::object::JIT_FLAG_NO_INLINE_SET))
    /// to the helpers. Never cleared.
    pub fn add_jit_flags(&mut self, handle: Handle, bits: u8) {
        if let Some(o) = self.heap.get_mut(handle).and_then(Cell::as_object_mut) {
            o.add_jit_flags(bits);
        }
    }

    /// Whether the object at `handle` is flagged a realm's global object
    /// ([`JIT_FLAG_GLOBAL`](crate::object::JIT_FLAG_GLOBAL)), a `node:vm`
    /// context's contextified one included.
    #[must_use]
    pub fn is_flagged_global(&self, handle: Handle) -> bool {
        self.heap
            .get(handle)
            .and_then(Cell::as_object)
            .is_some_and(|o| o.jit_flags() & crate::object::JIT_FLAG_GLOBAL != 0)
    }

    /// Flags the object at `handle` watched by a prototype-chain cache
    /// ([`JIT_FLAG_WATCHED`](crate::object::JIT_FLAG_WATCHED)); a no-op for
    /// any other cell.
    #[cfg(all(feature = "jit", jit_native))]
    pub(crate) fn jit_watch(&mut self, handle: Handle) {
        if let Some(o) = self.heap.get_mut(handle).and_then(Cell::as_object_mut) {
            o.watch();
        }
    }

    /// The kind (`is_set`) of the strong collection at `handle`, and the
    /// default `[[Prototype]]` of that kind (`coll_default`), for compiled
    /// code's inline lookup proof (`crate::jit::coll`).
    #[cfg(all(feature = "jit", jit_native))]
    #[must_use]
    pub(crate) fn jit_coll_default(&self, handle: Handle) -> Option<(bool, Option<Handle>)> {
        match self.heap.get(handle) {
            Some(Cell::Collection {
                is_set,
                is_weak: false,
                ..
            }) => Some((*is_set, self.running_coll_default(*is_set))),
            _ => None,
        }
    }

    /// Whether `handle` is an engine-owned byte store (`ByteStore::Owned`),
    /// the only kind compiled code reads in place.
    #[cfg(all(feature = "jit", jit_native))]
    #[must_use]
    pub(crate) fn jit_owned_bytes(&self, handle: Handle) -> bool {
        matches!(
            self.heap.get(handle),
            Some(Cell::Bytes(crate::cell::ByteStore::Owned(_)))
        )
    }

    /// The object at `handle`, if it is one (for the compiled tier's caches).
    #[cfg(all(feature = "jit", jit_native))]
    #[must_use]
    pub(crate) fn jit_object(&self, handle: Handle) -> Option<&crate::object::Object> {
        self.heap.get(handle)?.as_object()
    }

    /// The auxiliary property object of the non-object cell at `handle`, if it
    /// has one. A cell keeps its auxiliary object for life, except across a
    /// [`swap_cell_state`](Self::swap_cell_state) (see [`jit_cell_swaps`](Self::jit_cell_swaps)).
    #[cfg(all(feature = "jit", jit_native))]
    #[must_use]
    pub(crate) fn jit_aux_of(&self, handle: Handle) -> Option<Handle> {
        // (An owing closure has none: compiled code's paths over one take
        // their general path, which materializes it.)
        self.aux_props.get(&handle.to_raw()).copied()
    }

    /// How many [`swap_cell_state`](Self::swap_cell_state)s have run: while it is
    /// unchanged, a handle names the same cell and auxiliary object.
    #[cfg(all(feature = "jit", jit_native))]
    #[must_use]
    pub(crate) fn jit_cell_swaps(&self) -> u32 {
        self.cell_swaps
    }

    /// A new ordinary object whose `[[Prototype]]` is `proto` (what
    /// [`new_object`](Self::new_object) and then
    /// [`set_object_proto`](Self::set_object_proto) make).
    #[cfg(all(feature = "jit", jit_native))]
    pub(crate) fn jit_new_object_with_proto(&mut self, proto: Handle) -> Handle {
        let mut obj = Object::new(Rc::clone(&self.root_shape));
        obj.set_proto(Some(proto));
        let h = self.heap.alloc(Cell::Object(obj));
        // The write barrier of a fresh (young) container: no old→young edge
        // to record, only the incremental marker's shading.
        if let Some(marker) = self.incremental.as_mut() {
            marker.mark_grey(proto);
        }
        h
    }

    /// Adds a data property to the object at `handle` by adopting the child
    /// shape `to` (see [`Object::jit_adopt_child`](crate::object::Object::jit_adopt_child)),
    /// unless the object has reached the dictionary threshold; `false`, having
    /// changed nothing, otherwise.
    #[cfg(all(feature = "jit", jit_native))]
    pub(crate) fn jit_add_transition(
        &mut self,
        handle: Handle,
        to: Rc<crate::shape::Shape>,
        value: NanBox,
    ) -> bool {
        let threshold = self.limits.object_dictionary_threshold;
        let Some(o) = self.heap.get_mut(handle).and_then(Cell::as_object_mut) else {
            return false;
        };
        if o.shaped_shape()
            .is_none_or(|s| s.len() as usize >= threshold)
            || !o.jit_adopt_child(to, value)
        {
            return false;
        }
        if o.len() as usize == crate::object::INLINE_SLOTS + 1 {
            // (Compiled code's inline add of a first spilled slot takes its
            // part from the pool.)
            self.heap.top_up_extra_pool();
        }
        self.write_barrier(handle, value);
        true
    }

    /// The object at `handle` when compiled code may cache a property lookup
    /// through it: an ordinary shaped object, neither host-exotic nor a
    /// primitive wrapper (the objects the prototype-chain cache accepts).
    #[cfg(all(feature = "jit", jit_native))]
    #[must_use]
    pub(crate) fn jit_chain_object(&self, handle: Handle) -> Option<&crate::object::Object> {
        let o = self.heap.get(handle)?.as_object()?;
        let shape = o.shaped_shape()?;
        (!shape.is_wrapper() && !self.is_host_exotic(handle)).then_some(o)
    }

    /// The byte offset, within a `Realm`, of the "incremental marking is
    /// running" flag compiled code tests before a store that skips the write
    /// barrier's helper.
    #[cfg(all(feature = "jit", jit_native))]
    #[must_use]
    pub(crate) fn jit_marking_offset() -> usize {
        core::mem::offset_of!(Realm, jit_marking)
    }

    /// The byte offset, within a `Realm`, of `proto_index_accessor_dirty` (a
    /// `bool`), which compiled code's inline `push` requires clear (as
    /// [`array_push_plain`](Self::array_push_plain) does).
    #[cfg(all(feature = "jit", jit_native))]
    #[must_use]
    pub(crate) fn jit_proto_index_dirty_offset() -> usize {
        core::mem::offset_of!(Realm, proto_index_accessor_dirty)
    }

    /// The byte offset, within a `Realm`, of `jit_function_proto` (a
    /// `u64`: `%Function.prototype%`'s value bits), which compiled code's
    /// inline `typeof` of an ordinary object compares with.
    #[cfg(all(feature = "jit", jit_native))]
    #[must_use]
    pub(crate) fn jit_function_proto_offset() -> usize {
        core::mem::offset_of!(Realm, jit_function_proto)
    }

    /// The byte offset, within a `Realm`, of `jit_array_proto_default` (a
    /// `bool`), which compiled code's inline array allocation requires set.
    #[cfg(all(feature = "jit", jit_native))]
    #[must_use]
    pub(crate) fn jit_array_proto_default_offset() -> usize {
        core::mem::offset_of!(Realm, jit_array_proto_default)
    }

    /// The byte offsets, within a `Realm`, of `jit_array_tag` and
    /// `jit_coll_tag` (bytes), which compiled code's array and collection
    /// paths compare a cell's `[[Prototype]]` record with.
    #[cfg(all(feature = "jit", jit_native))]
    #[must_use]
    pub(crate) fn jit_array_tag_offset() -> usize {
        core::mem::offset_of!(Realm, jit_array_tag)
    }

    /// See [`Realm::jit_array_tag_offset`].
    #[cfg(all(feature = "jit", jit_native))]
    #[must_use]
    pub(crate) fn jit_coll_tag_offset() -> usize {
        core::mem::offset_of!(Realm, jit_coll_tag)
    }

    /// The byte offset, within a `Realm`, of `jit_vmfn_plain` (a `bool`),
    /// which compiled code's inline closure allocation requires set.
    #[cfg(all(feature = "jit", jit_native))]
    #[must_use]
    pub(crate) fn jit_vmfn_plain_offset() -> usize {
        core::mem::offset_of!(Realm, jit_vmfn_plain)
    }

    /// The byte offset, within a `Realm`, of `jit_vmfn_realm` (a `u8`),
    /// the realm byte compiled code's inline closure allocation writes.
    #[cfg(all(feature = "jit", jit_native))]
    #[must_use]
    pub(crate) fn jit_vmfn_realm_offset() -> usize {
        core::mem::offset_of!(Realm, jit_vmfn_realm)
    }

    /// Where compiled code's inline back-edge poll reads the collection
    /// trigger: the offsets of [`gc_pressure`](Self::gc_pressure)'s counter
    /// and of [`gc_next_threshold`](Self::gc_next_threshold)'s field.
    #[cfg(all(feature = "jit", jit_native))]
    #[must_use]
    pub(crate) fn jit_gc_trigger_offsets() -> (usize, usize) {
        (
            core::mem::offset_of!(Realm, heap) + Heap::<Cell>::allocs_since_gc_offset(),
            core::mem::offset_of!(Realm, gc_threshold),
        )
    }

    /// Recomputes `jit_array_proto_default` after either array prototype
    /// pointer changed: exactly when `new_array_cell` records nothing.
    fn refresh_array_proto_default(&mut self) {
        self.refresh_realm_tags();
    }

    /// What compiled code's inline object allocation reads, as byte offsets
    /// within a `Realm`: the heap's free-list and counters (see
    /// [`crate::heap::HeapAllocOffsets`], here `Realm`-relative) and the root
    /// shape's `Rc` word and the default object prototype's raw word,
    /// `(heap, root_shape, default_proto)`.
    #[cfg(all(feature = "jit", jit_native))]
    #[must_use]
    pub(crate) fn jit_alloc_offsets() -> (crate::heap::HeapAllocOffsets, usize, usize) {
        let h = crate::heap::jit_heap_alloc_offsets();
        let heap = core::mem::offset_of!(Realm, heap);
        (
            crate::heap::HeapAllocOffsets {
                free_ptr: heap + h.free_ptr,
                free_len: heap + h.free_len,
                allocs_since_gc: heap + h.allocs_since_gc,
                pool_ptr: heap + h.pool_ptr,
                pool_len: heap + h.pool_len,
                rare_pool_ptr: heap + h.rare_pool_ptr,
                rare_pool_len: heap + h.rare_pool_len,
            },
            core::mem::offset_of!(Realm, root_shape),
            core::mem::offset_of!(Realm, jit_default_proto),
        )
    }

    /// The byte offsets, within a `Realm`, of the owing closures list's
    /// data-pointer, length and capacity words (`(ptr, len, cap)`, probed: a
    /// `Vec`'s word order is unspecified), for compiled code that appends a
    /// closure it just made to it while it has room (see
    /// [`defer_vm_fn_prototype`](Self::defer_vm_fn_prototype)).
    #[cfg(all(feature = "jit", jit_native))]
    #[must_use]
    pub(crate) fn jit_owed_offsets() -> (usize, usize, usize) {
        // Length 1, capacity 16: the three words all differ.
        let mut v: Vec<u64> = Vec::with_capacity(16);
        v.push(1);
        let vec = core::ptr::addr_of!(v) as usize;
        let word = core::mem::size_of::<usize>();
        let (mut ptr, mut len, mut cap) = (usize::MAX, usize::MAX, usize::MAX);
        for i in 0..core::mem::size_of::<Vec<u64>>() / word {
            // SAFETY: the i-th word of the live `Vec`, in bounds.
            #[allow(unsafe_code)]
            let w = unsafe { *((vec + i * word) as *const usize) };
            if w == v.as_ptr() as usize {
                ptr = i * word;
            } else if w == 1 {
                len = i * word;
            } else if w == v.capacity() {
                cap = i * word;
            }
        }
        assert!(
            ptr != usize::MAX && len != usize::MAX && cap != usize::MAX,
            "could not derive the owing closures list's offsets"
        );
        let field = core::mem::offset_of!(Realm, owed_fn_protos);
        (field + ptr, field + len, field + cap)
    }

    /// The byte offsets, within a `Realm`, of [`Self::vm_gen_native`], its
    /// count, the heap's handle epoch (`u32`) and its GC-verification state
    /// word (null when off): what a natively resumed generator's emitted code
    /// reads (`crate::jit::gen_native`).
    #[cfg(all(feature = "jit", jit_native))]
    #[must_use]
    pub(crate) fn jit_gen_native_offsets() -> (usize, usize, usize, usize) {
        let heap = core::mem::offset_of!(Realm, heap);
        let (epoch, poison) = crate::heap::jit_heap_epoch_poison_offsets();
        (
            core::mem::offset_of!(Realm, vm_gen_native),
            core::mem::offset_of!(Realm, vm_gen_native_n),
            heap + epoch,
            heap + poison,
        )
    }

    /// `Realm`-relative offset of the heap's handle epoch (a `u32`).
    #[cfg(all(feature = "jit", jit_native))]
    pub(crate) const fn jit_heap_epoch_offset() -> usize {
        core::mem::offset_of!(Realm, heap) + crate::heap::jit_heap_epoch_offset()
    }

    /// The byte offsets, within a `Realm`, of the object heap's slot-array
    /// data-pointer and length words (see [`jit_arena_slots`](Self::jit_arena_slots)),
    /// for compiled code that reads them directly: `(ptr_off, len_off)`.
    #[cfg(all(feature = "jit", jit_native))]
    #[must_use]
    pub(crate) fn jit_heap_offsets() -> (usize, usize) {
        let (p, l) = crate::heap::jit_heap_slots_offsets();
        let heap = core::mem::offset_of!(Realm, heap);
        (heap + p, heap + l)
    }

    /// Whether every property access on `handle` must go to the host (a module
    /// namespace exotic object).
    #[must_use]
    #[inline]
    pub fn is_host_exotic(&self, handle: Handle) -> bool {
        !self.host_exotic.is_empty() && self.host_exotic.contains(&handle.to_raw())
    }

    /// Whether the typed-array view at `handle` auto-tracks its buffer's length.
    #[must_use]
    pub fn is_length_tracking(&self, handle: Handle) -> bool {
        self.length_tracking_views.contains(&handle.to_raw())
    }

    /// Whether the typed-array view at `handle` is currently *out of bounds*
    /// (spec `IsTypedArrayOutOfBounds`). A **fixed-length** view is out of bounds
    /// when its `[[ByteOffset]] + length·elem_size` exceeds the backing buffer's
    /// current byte length (e.g. the resizable buffer was shrunk below the view's
    /// declared extent), or its offset itself is past the end. A **length-tracking**
    /// view re-spans on resize, so it is out of bounds only when its `[[ByteOffset]]`
    /// alone exceeds the current byte length (the buffer shrank below where the view
    /// starts). A detached buffer is reported separately. Returns `false` for a
    /// non-view.
    #[must_use]
    pub fn typed_array_out_of_bounds(&self, handle: Handle) -> bool {
        let Some((bytes, off, len, kind)) = self.typed_view(handle) else {
            return false;
        };
        let cur = self.bytes_len(bytes).unwrap_or(0);
        if self.length_tracking_views.contains(&handle.to_raw()) {
            // A length-tracking view's extent always equals the current buffer end,
            // so it is out of bounds only when its start offset is past that end.
            return off > cur;
        }
        let size = typed_elem_size(kind);
        off.checked_add(len.saturating_mul(size))
            .is_none_or(|end| end > cur)
    }

    /// Records the realm's `Object.prototype`, applied to subsequently-created
    /// plain objects (so they inherit `toString`, `hasOwnProperty`, …).
    pub fn set_default_object_proto(&mut self, proto: Handle) {
        // (An intrinsic slot changes: see `note_epoch_intrinsics`.)
        self.intrinsic_slot_changed();
        self.default_object_proto = Some(proto);
        self.jit_default_proto = proto.to_raw();
        // (A created realm's inline closure may owe its `prototype` only
        // with its own `%Object.prototype%` running.)
        if self.in_created_realm {
            self.jit_vmfn_plain = false;
        }
    }

    /// The realm's `%Object.prototype%`, if wired.
    #[must_use]
    pub fn default_object_proto(&self) -> Option<Handle> {
        self.default_object_proto
    }

    /// The auxiliary property object for a non-object cell, created on first use.
    fn aux_object(&mut self, handle: Handle) -> Handle {
        self.materialize_fn_proto(handle);
        if let Some(h) = self.aux_props.get(&handle.to_raw()) {
            return *h;
        }
        let obj = self.new_object();
        self.cell_link_changed(handle);
        self.coll_default_to_explicit(handle);
        if matches!(self.heap.get(handle), Some(Cell::Str(_))) {
            self.str_special = true;
            // (A memoized result may be this very cell, which is no longer
            // a plain string.)
            self.str_int_memo = None;
            self.str_str_memo = None;
        }
        // An own property on a typed array (maybe a `length`).
        if matches!(self.heap.get(handle), Some(Cell::TypedArray { .. })) {
            self.taint_typed_len();
        }
        self.aux_props.insert(handle.to_raw(), obj);
        self.mark_array_side_state(handle);
        self.note_aux_link(handle, obj);
        obj
    }

    /// The `aux_links` entry of the cell whose raw handle is `raw`.
    #[inline]
    fn aux_link_at(raw: u64) -> usize {
        (raw as usize) & (AUX_LINKS - 1)
    }

    /// Records in `aux_links` that `aux` is the auxiliary object of the cell
    /// at `handle`, when that is an array that is not host-exotic.
    #[inline]
    pub(crate) fn note_aux_link(&mut self, handle: Handle, aux: Handle) {
        if matches!(self.heap.get(handle), Some(Cell::Array(_))) && !self.is_host_exotic(handle) {
            self.set_aux_link(handle, aux);
        }
    }

    /// [`note_aux_link`](Self::note_aux_link) of an array known not to be
    /// host-exotic (a fresh one).
    #[inline]
    fn set_aux_link(&mut self, handle: Handle, aux: Handle) {
        self.aux_links_used = true;
        self.aux_links[Self::aux_link_at(handle.to_raw())] = AuxLink {
            cell: NanBox::handle(handle.to_raw()).to_bits(),
            aux: NanBox::handle(aux.to_raw()).to_bits(),
        };
    }

    /// The auxiliary object of the array at `handle` by its `aux_links`
    /// entry, if the table holds one for it (else `aux_props` must be asked).
    #[inline]
    fn aux_link_of(&self, handle: Handle) -> Option<Handle> {
        let e = &self.aux_links[Self::aux_link_at(handle.to_raw())];
        (e.cell == NanBox::handle(handle.to_raw()).to_bits())
            .then(|| NanBox::from_bits(e.aux).as_handle().map(Handle::from_raw))
            .flatten()
    }

    /// Empties `aux_links` (before a collection), or with `cells` only the
    /// entries of those cells (a cell swap).
    fn aux_links_clear(&mut self, cells: Option<[Handle; 2]>) {
        if !self.aux_links_used {
            return;
        }
        match cells {
            None => {
                *self.aux_links = [AuxLink::EMPTY; AUX_LINKS];
                self.aux_links_used = false;
            }
            Some(hs) => {
                for h in hs {
                    let e = &mut self.aux_links[Self::aux_link_at(h.to_raw())];
                    if e.cell == NanBox::handle(h.to_raw()).to_bits() {
                        *e = AuxLink::EMPTY;
                    }
                }
            }
        }
    }

    /// `Realm`-relative offset of the `aux_links` table's pointer (the
    /// `Box`'s one word), for compiled code's named-property read of an
    /// array (`jit::props`).
    #[cfg(all(feature = "jit", jit_native))]
    pub(crate) const fn jit_aux_links_offset() -> usize {
        core::mem::offset_of!(Realm, aux_links)
    }

    /// Records on the array at `handle` (no-op for any other cell) that it now
    /// has side-table state (see [`crate::cell::ArrayElems`]): called wherever
    /// an array gains an auxiliary object, a sparse length, or a frozen/sealed
    /// mark.
    fn mark_array_side_state(&mut self, handle: Handle) {
        match self.heap.get_mut(handle) {
            Some(Cell::Array(a)) => a.mark_side_state(),
            // (A promise's side state: see `PromiseState::tainted`.)
            Some(Cell::Promise(s)) => s.tainted = true,
            _ => {}
        }
    }

    /// Records on the array at `handle` (no-op for any other cell) that its
    /// `[[Prototype]]` was set explicitly (see [`crate::cell::ArrayElems`]):
    /// called wherever a non-object cell's prototype link is recorded.
    fn mark_array_proto_set(&mut self, handle: Handle) {
        match self.heap.get_mut(handle) {
            Some(Cell::Array(a)) => a.mark_proto_set(),
            Some(Cell::Promise(s)) => s.tainted = true,
            _ => {}
        }
    }

    /// [`plain_array_root_proto`](Realm::plain_array_root_proto) together
    /// with the array's dense elements, from one heap lookup: for such an
    /// array (never any side-table state) the elements are exactly its
    /// indices below `length`, each a plain data property unless a hole.
    #[must_use]
    #[inline(always)]
    pub(crate) fn plain_root_array_elems(&self, handle: Handle) -> Option<(Handle, &[NanBox])> {
        match self.heap.get(handle) {
            Some(Cell::Array(a)) if !a.has_side_state() => Some((self.plain_array_default(a)?, a)),
            _ => None,
        }
    }

    /// The default `[[Prototype]]` the array `a` carries by its record when
    /// that is the first realm's (`root_array_proto`) or, while a created
    /// realm runs, that realm's own (its tag, `jit_array_tag`); `None` for
    /// an explicit link or another created realm's.
    #[inline(always)]
    fn plain_array_default(&self, a: &crate::cell::ArrayElems) -> Option<Handle> {
        match a.proto_tag() {
            crate::cell::ARRAY_PROTO_MAIN => self.root_array_proto,
            t => self.plain_array_default_tagged(t),
        }
    }

    /// [`plain_array_default`](Self::plain_array_default) of a tag other
    /// than the first realm's.
    #[inline(never)]
    fn plain_array_default_tagged(&self, t: u8) -> Option<Handle> {
        match t {
            crate::cell::ARRAY_PROTO_SET => None,
            t if self.in_created_realm && t == self.jit_array_tag => self.running_array_default(),
            _ => None,
        }
    }

    /// Whether the array at `handle` carries the running realm's default
    /// `[[Prototype]]` record (its tag is `jit_array_tag`): the arrays
    /// compiled code tests by that byte.
    #[inline]
    pub(crate) fn array_tag_is_running(&self, handle: Handle) -> bool {
        matches!(self.heap.get(handle), Some(Cell::Array(a)) if a.proto_tag() == self.jit_array_tag)
    }

    /// Whether the cell at `handle` is an array that owns no named property
    /// and whose `[[Prototype]]` is the realm's first `%Array.prototype%`, as
    /// its two sticky flags tell (`None` for any other cell, or when a flag is
    /// set and the side tables must be asked).
    #[must_use]
    pub(crate) fn plain_array_root_proto(&self, handle: Handle) -> Option<Handle> {
        match self.heap.get(handle) {
            Some(Cell::Array(a)) if !a.has_side_state() => self.plain_array_default(a),
            _ => None,
        }
    }

    /// Whether the array at `handle` has never had side-table state: its
    /// `length` is its dense element count and its in-bounds elements are plain
    /// data properties. `false` for any other cell.
    #[must_use]
    #[cfg(test)]
    #[cfg_attr(not(all(feature = "jit", jit_native)), allow(dead_code))]
    pub(crate) fn array_is_side_free(&self, handle: Handle) -> bool {
        matches!(self.heap.get(handle), Some(Cell::Array(a)) if !a.has_side_state())
    }

    /// The `.prototype` object for the constructor function with id `func_id`,
    /// creating a fresh empty object on first access.
    pub fn function_prototype(&mut self, func_id: u32) -> Handle {
        if let Some(h) = self.fn_protos.get(&func_id) {
            return *h;
        }
        let proto = self.new_object();
        self.fn_protos.insert(func_id, proto);
        // Back-link `proto.constructor` to the function (non-enumerable), so
        // `instance.constructor === Foo` and `instance.constructor.name`.
        if let Some(ctor) = self.fn_ctor.get(&func_id).copied() {
            self.set_hidden_property(proto, "constructor", NanBox::handle(ctor.to_raw()));
        }
        proto
    }

    /// The already-materialized `.prototype` object for `func_id`, if any — so a
    /// caller can tell a fresh allocation from a reused one without forcing it.
    #[must_use]
    pub fn function_prototype_cached(&self, func_id: u32) -> Option<Handle> {
        self.fn_protos.get(&func_id).copied()
    }

    /// Reassigns a constructor function's `.prototype` (`Fn.prototype = obj`).
    pub fn set_function_prototype(&mut self, func_id: u32, proto: Handle) {
        self.fn_protos.insert(func_id, proto);
    }

    /// Gives the freshly made VM function `f`, which owns no named property
    /// yet, what `MakeConstructor` leaves: a new ordinary object (inheriting
    /// the default `Object.prototype`) whose own non-enumerable `constructor`
    /// is `f`, as `f`'s own writable, non-enumerable, non-configurable
    /// `prototype`, followed by the hidden `marker` key set to `true`. Exactly
    /// the objects, layouts and marks that setting each property, then marking
    /// it, leaves (see `nbvm::init_fn_prototype`), built directly from two
    /// cached layouts. `false`, having changed nothing, when `f` already has
    /// named properties or is not a VM function; the caller then takes the
    /// general path.
    pub(crate) fn init_vm_fn_prototype(&mut self, f: Handle, marker: &str) -> bool {
        if !matches!(self.heap.get(f), Some(Cell::VmFunction { .. }))
            || self.aux_props.contains_key(&f.to_raw())
        {
            return false;
        }
        let (ctor_shape, aux_shape) = match &self.vm_fn_proto_shapes {
            Some((c, a, m)) if m.as_ref() == marker => (Rc::clone(c), Rc::clone(a)),
            _ => {
                // Layouts that carry the attributes themselves (every key
                // hidden, `prototype` non-configurable), so neither object
                // needs an attribute-mark part: that part's allocation, and
                // its release when a short-lived closure dies, were most of
                // the cost of making one.
                let c = Shape::implied_ctor_layout(&self.root_shape, "constructor");
                let a =
                    Shape::implied_ctor_layout(&self.root_shape.transition("prototype"), marker);
                self.vm_fn_proto_shapes = Some((Rc::clone(&c), Rc::clone(&a), Rc::from(marker)));
                (c, a)
            }
        };
        let default_proto = self.default_object_proto;
        let fv = NanBox::handle(f.to_raw());
        let Some(proto_obj) = Object::with_implied_ctor_attrs(ctor_shape, [fv], default_proto)
        else {
            return false;
        };
        let proto = self.heap.alloc(Cell::Object(proto_obj));
        let pv = NanBox::handle(proto.to_raw());
        let Some(aux_obj) =
            Object::with_implied_ctor_attrs(aux_shape, [pv, NanBox::boolean(true)], default_proto)
        else {
            return false;
        };
        let aux = self.heap.alloc(Cell::Object(aux_obj));
        if let (Some(p), Some(marker)) = (default_proto, self.incremental.as_mut()) {
            marker.mark_grey(p);
        }
        // Both containers are fresh (young), so neither store records an
        // old→young edge: each barrier reduces to the incremental marker's
        // shading.
        self.shade_stored(fv);
        self.cell_link_changed(f);
        self.aux_props.insert(f.to_raw(), aux);
        self.shade_stored(pv);
        true
    }

    /// [`init_vm_fn_prototype`](Self::init_vm_fn_prototype) deferred: marks
    /// the fresh VM closure `f` (no named property yet) as *owing* its
    /// `prototype` and constructible marker, which
    /// [`materialize_fn_proto`](Self::materialize_fn_proto) makes when they
    /// are first needed — making them was most of the cost of creating a
    /// closure, and most closures are only ever called. `false`, having
    /// changed nothing, when the deferral is not available (several realms,
    /// whose default `[[Prototype]]` depends on the running one; intrinsics
    /// not set up; `f` already has named properties); the caller then makes
    /// them now.
    ///
    /// Nothing outside the VM ever sees an owing closure: every hand-over of
    /// the realm to the host materializes them all first
    /// ([`materialize_owed_fn_protos`](Self::materialize_owed_fn_protos)).
    /// Inside the realm, every reader of a closure's own properties sees the
    /// owed ones (through `owed_fn_props`: keys, attributes and the marker's
    /// value); every writer, and every read of the `prototype` value (the
    /// VM's `Get` paths, construction, `instanceof`), materializes first.
    pub(crate) fn defer_vm_fn_prototype(&mut self, f: Handle) -> bool {
        if (self.in_created_realm && !self.may_owe_in_created_realm(f))
            || self.default_object_proto.is_none()
            || self.aux_props.contains_key(&f.to_raw())
        {
            return false;
        }
        self.defer_fresh_vm_fn_prototype(f)
    }

    /// [`defer_vm_fn_prototype`](Self::defer_vm_fn_prototype) of a closure
    /// known to have no auxiliary object (compiled code's inline closure,
    /// just made in the main realm of a single-realm run).
    pub(crate) fn defer_fresh_vm_fn_prototype(&mut self, f: Handle) -> bool {
        debug_assert!(!self.aux_props.contains_key(&f.to_raw()));
        if (self.in_created_realm && !self.may_owe_in_created_realm(f))
            || self.default_object_proto.is_none()
        {
            return false;
        }
        if self.owed_fn_props.is_none() {
            // Its own layout node (no real object ever shares it, so no
            // shape-keyed cache can mistake one for it).
            let shape = Shape::implied_ctor_layout(
                &self.root_shape.transition("prototype"),
                crate::nbvm::VM_CTOR,
            );
            self.owed_fn_props = Object::with_implied_ctor_attrs(
                shape,
                [NanBox::undefined(), NanBox::boolean(true)],
                None,
            );
        }
        let Some(Cell::VmFunction { owes_proto, .. }) = self.heap.get_mut(f) else {
            return false;
        };
        // (Compiled code may have set it already, its list full.)
        *owes_proto = true;
        self.owed_fn_protos.push(f.to_raw());
        true
    }

    /// Whether `h` is a VM closure that owes its `prototype` (see
    /// [`defer_vm_fn_prototype`](Self::defer_vm_fn_prototype)).
    #[must_use]
    #[inline]
    pub(crate) fn fn_owes_proto(&self, h: Handle) -> bool {
        !self.owed_fn_protos.is_empty()
            && matches!(
                self.heap.get(h),
                Some(Cell::VmFunction {
                    owes_proto: true,
                    ..
                })
            )
    }

    /// Makes the owed `prototype` and constructible marker of the VM closure
    /// `h` (see [`defer_vm_fn_prototype`](Self::defer_vm_fn_prototype)), if it
    /// owes them: exactly what creating it would have made. A no-op
    /// otherwise.
    #[inline]
    pub(crate) fn materialize_fn_proto(&mut self, h: Handle) {
        if self.fn_owes_proto(h) {
            self.materialize_owing(h);
        }
    }

    /// [`materialize_fn_proto`](Self::materialize_fn_proto) when `key` is
    /// `prototype`: what a read of the value of `h[key]` needs first.
    #[inline]
    pub(crate) fn materialize_fn_proto_for(&mut self, h: Handle, key: &str) {
        if key == "prototype" {
            self.materialize_fn_proto(h);
        }
    }

    /// [`materialize_fn_proto_for`](Self::materialize_fn_proto_for) of `h`
    /// and every object on its prototype chain: what a `[[Get]]` of `key`
    /// from `h` that may read it from any of them needs first.
    pub(crate) fn materialize_chain_for(&mut self, h: Handle, key: &str) {
        if key != "prototype" || self.owed_fn_protos.is_empty() {
            return;
        }
        let mut cur = Some(h);
        // (A chain is acyclic; stay bounded on a pathological one.)
        for _ in 0..100_000 {
            let Some(c) = cur else { break };
            self.materialize_fn_proto(c);
            cur = self.object_proto(c);
        }
    }

    /// Whether the fresh closure `f`, made in the running created realm,
    /// may owe its `prototype`: it is noted as that realm's (its per-slot
    /// tag), whose default-prototype records name the `%Object.prototype%`
    /// it runs with — so the owed object can be made later, whichever realm
    /// runs then, with the `[[Prototype]]` making it now would give it.
    fn may_owe_in_created_realm(&self, f: Handle) -> bool {
        self.is_running_realm_fn(f)
            && self
                .realm_defaults
                .get(self.running_realm as usize)
                .is_some_and(|d| {
                    d.object_proto.is_some() && d.object_proto == self.default_object_proto
                })
    }

    #[cold]
    #[inline(never)]
    fn materialize_owing(&mut self, h: Handle) {
        if let Some(Cell::VmFunction { owes_proto, .. }) = self.heap.get_mut(h) {
            *owes_proto = false;
        }
        // A created realm's closure gets its own realm's `%Object.prototype%`
        // (`may_owe_in_created_realm`), whichever realm runs now.
        let own = match self.fn_realm_no(h) {
            // (A main-realm closure made owing while another realm runs:
            // the main realm's own `%Object.prototype%`.)
            0 if self.running_realm != 0 => self.main_object_proto,
            0 => None,
            n if u32::from(n) == self.running_realm => None,
            n => self
                .realm_defaults
                .get(usize::from(n))
                .and_then(|d| d.object_proto),
        };
        let running = own.map(|p| self.default_object_proto.replace(p));
        let made = self.init_vm_fn_prototype(h, crate::nbvm::VM_CTOR);
        if let Some(p) = running {
            self.default_object_proto = p;
        }
        debug_assert!(made, "an owing closure has no auxiliary object");
    }

    /// Whether some VM closure may still owe its `prototype`.
    #[must_use]
    #[inline]
    pub(crate) fn has_owed_fn_protos(&self) -> bool {
        !self.owed_fn_protos.is_empty()
    }

    /// Materializes every owing VM closure (see
    /// [`defer_vm_fn_prototype`](Self::defer_vm_fn_prototype)): run before
    /// the realm is handed to the host, which never sees an owing one.
    #[cold]
    #[inline(never)]
    pub(crate) fn materialize_owed_fn_protos(&mut self) {
        let mut owed = core::mem::take(&mut self.owed_fn_protos);
        for &raw in &owed {
            let h = Handle::from_raw(raw);
            // (`peek`: an entry an incremental sweep freed since is no use
            // of a freed handle; its slot's generation has moved on.)
            if matches!(
                self.heap.peek(h),
                Some(Cell::VmFunction {
                    owes_proto: true,
                    ..
                })
            ) {
                self.materialize_owing(h);
            }
        }
        // Keep the allocation for the next batch.
        owed.clear();
        if self.owed_fn_protos.is_empty() {
            self.owed_fn_protos = owed;
        }
        self.owed_fn_protos_old = 0;
    }

    /// The own-property object of `h` as a reader sees it: its auxiliary
    /// object, or for an owing VM closure the owed properties'
    /// (`owed_fn_props`).
    #[inline]
    fn aux_obj(&self, h: Handle) -> Option<&Object> {
        match self.aux_props.get(&h.to_raw()) {
            Some(a) => self.heap.get(*a).and_then(Cell::as_object),
            None if self.fn_owes_proto(h) => self.owed_fn_props.as_ref(),
            None => None,
        }
    }

    /// Whether every own property `key` of the cell at `h` lives in its
    /// auxiliary object: any key of a built-in function (`Cell::Native`,
    /// `Cell::BoundNative`), a key of an array other than `length` and an
    /// index (here: any key starting with a digit).
    #[must_use]
    pub(crate) fn aux_named_key(&self, h: Handle, key: &str) -> bool {
        match self.heap.get(h) {
            Some(Cell::Native(_) | Cell::BoundNative { .. }) => true,
            Some(Cell::Array(_)) => {
                key != "length" && !key.as_bytes().first().is_some_and(u8::is_ascii_digit)
            }
            _ => false,
        }
    }

    /// The value of the own **data** property `key` of the built-in
    /// function at `h` (a `Cell::Native`, whose own properties all live in
    /// its auxiliary object: `has_own` / `get_property` read nothing else
    /// for one) — `F.prototype`, `Object.keys`, `Math.max`'s `name` — which
    /// is then `F[key]` (`[[Get]]` finds the own data property first).
    /// `None` for anything else (another cell, an absent key, an accessor).
    /// The slot is found through the site's inline cache `cache`, armed with
    /// the auxiliary object's shape (as `vm_fn_cached_get` arms it for a
    /// closure's): an ordinary object of that shape owns `key` in that slot
    /// too, so the cache's other readers stay right.
    ///
    /// Likewise a bound built-in (`Array.prototype.slice`, a
    /// `Cell::BoundNative`) and an array's named key (`Array.prototype
    /// .slice`: an array's own properties are its indices, its `length` and
    /// what its auxiliary object holds) — see [`aux_named_key`](Self::aux_named_key).
    #[must_use]
    pub fn native_own_data(
        &self,
        h: Handle,
        key: &str,
        cache: &mut crate::ic::PropertyCache,
    ) -> Option<NanBox> {
        if !self.aux_named_key(h, key) {
            return None;
        }
        let o = self.aux_obj(h)?;
        if !o.has_no_accessors() && o.accessor(key).is_some() {
            return None;
        }
        o.cached_get(key, cache)
    }

    /// The auxiliary object of `h` for a change to it: an owing VM closure
    /// is materialized first (its owed properties are part of what changes).
    #[inline]
    fn aux_for_write(&mut self, h: Handle) -> Option<Handle> {
        self.materialize_fn_proto(h);
        self.aux_props.get(&h.to_raw()).copied()
    }

    /// Gives the function `f`, which owns no named property yet, its own
    /// `length` and `name` data properties, in that order, each `{ writable:
    /// false, enumerable: false, configurable: true }`: the same properties
    /// (and auxiliary object) that setting each, then marking it hidden and
    /// read-only, leaves, built in one step on a shared layout that carries
    /// the attributes (see [`Object::builtin_fn_props`]). `false`, having
    /// changed nothing, when `f` already has named properties or keeps none
    /// in an auxiliary object; the caller then takes the general path.
    pub fn init_builtin_fn_props(&mut self, f: Handle, length: NanBox, name: NanBox) -> bool {
        if self.aux_props.get(&f.to_raw()).is_some()
            || self.fn_owes_proto(f)
            || self.heap.get(f).is_none_or(|c| c.as_object().is_some())
            || !self.aux_eligible(f)
        {
            return false;
        }
        let shape = match &self.builtin_fn_shape {
            Some(s) => Rc::clone(s),
            None => {
                let s = Shape::builtin_fn_layout(&self.root_shape);
                self.builtin_fn_shape = Some(Rc::clone(&s));
                s
            }
        };
        // As `aux_object` makes it (through `new_object`), then the two adds.
        let mut obj = Object::builtin_fn_props(shape, length, name);
        let proto = self.default_object_proto;
        obj.set_proto(proto);
        let aux = self.heap.alloc(Cell::Object(obj));
        if let (Some(p), Some(marker)) = (proto, self.incremental.as_mut()) {
            marker.mark_grey(p);
        }
        self.cell_link_changed(f);
        self.aux_props.insert(f.to_raw(), aux);
        self.mark_array_side_state(f);
        self.write_barrier(aux, length);
        self.write_barrier(aux, name);
        true
    }

    /// Makes room for `cells` more heap cells, `fn_props` of them functions
    /// with own properties, so building a realm's intrinsics does not regrow
    /// (and copy) the heap's slot array and the property side table on the
    /// way.
    pub fn reserve_for_intrinsics(&mut self, cells: usize, fn_props: usize) {
        self.heap.reserve(cells);
        self.aux_props.reserve(fn_props);
    }

    /// Allocates a fresh empty object in the heap and returns its handle.
    pub fn new_object(&mut self) -> Handle {
        let mut obj = Object::new(Rc::clone(&self.root_shape));
        let proto = self.default_object_proto;
        // The `[[Prototype]]` goes in before the allocation: the same object
        // `set_object_proto` would leave, without finding it again. Its write
        // barrier reduces to the incremental marker's shading — a fresh
        // (young) container records no old→young edge.
        obj.set_proto(proto);
        let h = self.heap.alloc(Cell::Object(obj));
        if let (Some(p), Some(marker)) = (proto, self.incremental.as_mut()) {
            marker.mark_grey(p);
        }
        h
    }

    /// A fresh ordinary object whose one own property is the internal key
    /// `key` (non-enumerable, as [`set_hidden_property`](Self::set_hidden_property)
    /// leaves it) holding `value`, with `[[Prototype]]` `proto` — what
    /// [`new_object`](Self::new_object), `set_hidden_property` and
    /// [`set_object_proto`](Self::set_object_proto) make, built at once on a
    /// layout that carries the attribute itself (so no attribute-mark part is
    /// allocated). An `ArrayBuffer` object over its byte store is one.
    pub fn new_hidden_slot_object(
        &mut self,
        key: &str,
        value: NanBox,
        proto: Option<Handle>,
    ) -> Handle {
        let shape = match &self.hidden_slot_shape {
            Some((s, k)) if k.as_ref() == key => Rc::clone(s),
            _ => {
                let s = Shape::implied_ctor_layout(&self.root_shape, key);
                self.hidden_slot_shape = Some((Rc::clone(&s), Rc::from(key)));
                s
            }
        };
        let Some(obj) = Object::with_implied_ctor_attrs(shape, [value], proto) else {
            // (A one-key layout always holds one value.)
            let h = self.new_object();
            self.set_hidden_property(h, key, value);
            self.set_object_proto(h, proto);
            return h;
        };
        let h = self.heap.alloc(Cell::Object(obj));
        // A fresh (young) container records no old→young edge: each barrier
        // reduces to the incremental marker's shading.
        if let (Some(p), Some(marker)) = (proto, self.incremental.as_mut()) {
            marker.mark_grey(p);
        }
        self.shade_stored(value);
        h
    }

    /// Allocates a string value in the heap and returns its handle.
    pub fn new_string(&mut self, s: &str) -> Handle {
        self.heap.alloc(Cell::Str(Rope::from(s)))
    }

    /// `str[n]` for a string primitive `handle` and a Number key `n`: the
    /// one-unit string at that index, or `None` when `handle` is not a string or
    /// `n` is not an in-range integer index (the caller then takes the ordinary
    /// property path — an out-of-range index reads the prototype chain).
    ///
    /// A string's in-range indices are non-configurable own properties of the
    /// String exotic object (ECMA-262 10.4.3.5), so nothing can shadow them and
    /// answering here is exact. A `Concat` rope is flattened once in place, so
    /// a loop over a `+=`-built string stays linear.
    pub fn string_index_get(&mut self, handle: Handle, n: f64) -> Option<Handle> {
        if !((0.0..9_007_199_254_740_992.0).contains(&n) && n == (n as u64) as f64) {
            return None;
        }
        let unit = self.string_unit_at_seq(handle, n as usize)?;
        Some(self.unit_string(unit))
    }

    /// [`string_index_get`](Self::string_index_get) when it needs no work: a
    /// flat all-ASCII string's in-range integer index whose one-unit string
    /// is already interned (`interned_unit_string`). Reads the heap only;
    /// `None` leaves the read to the general path, which answers the same.
    #[cfg_attr(not(all(feature = "jit", jit_native)), allow(dead_code))]
    #[inline]
    pub(crate) fn string_index_interned(&self, handle: Handle, n: f64) -> Option<Handle> {
        let rope = self.heap.get(handle)?.as_str()?;
        let bytes = rope.as_leaf_bytes()?;
        if !(n >= 0.0 && n < bytes.len() as f64) {
            return None;
        }
        let i = n as usize;
        if i as f64 != n {
            return None;
        }
        let b = bytes[i];
        // (A byte index is the unit index only when every byte before it is
        // ASCII: the whole string's test, memoized.)
        if b >= 0x80 || !rope.is_ascii() {
            return None;
        }
        self.interned_unit_string(u16::from(b))
    }

    /// [`string_unit_at`](Self::string_unit_at) for in-order access: a non-ASCII
    /// flat string resumes from the last read's position (see `unit_cursor`),
    /// and a `Concat` rope is flattened in place first.
    pub fn string_unit_at_seq(&mut self, handle: Handle, i: usize) -> Option<u16> {
        let rope = self.heap.get(handle)?.as_str()?;
        if rope.as_leaf_bytes().is_none() {
            // A short walk down the tree reads a string still being appended
            // to without flattening it per read.
            let rope = rope.clone();
            if self.rope_walk_ok(&rope)
                && let Some(unit) = rope.unit_at_tree(i)
            {
                return unit;
            }
            self.flatten_string(handle);
        }
        let rope = self.heap.get(handle)?.as_str()?;
        let bytes = rope.as_leaf_bytes()?;
        if rope.is_ascii() {
            return bytes.get(i).map(|b| u16::from(*b));
        }
        let (b0, u0, same) = match &self.unit_cursor {
            Some((r, b, u)) if r.ptr_eq(rope) && *u <= i => (*b, *u, true),
            _ => (0, 0, false),
        };
        let (unit, b, u) = crate::wtf8::utf16_index_from(bytes, b0, u0, i)?;
        // (The cursor already holds this string: only its position moves.)
        if same && let Some((_, cb, cu)) = &mut self.unit_cursor {
            (*cb, *cu) = (b, u);
        } else {
            let rope = rope.clone();
            self.unit_cursor = Some((rope, b, u));
        }
        Some(unit)
    }

    /// The String of a `typeof` result `name` (one of
    /// [`type_of_value`](Self::type_of_value)'s): interned, so `typeof x`
    /// allocates nothing after the first time each name is produced. A
    /// String's identity is not observable. Any other text gets a fresh cell.
    pub fn type_name_string(&mut self, name: &str) -> Handle {
        const TYPE_NAMES: [&str; 8] = [
            "undefined",
            "object",
            "boolean",
            "number",
            "string",
            "symbol",
            "function",
            "bigint",
        ];
        let Some(i) = TYPE_NAMES.iter().position(|n| *n == name) else {
            return self.new_string(name);
        };
        // Revalidated on every hit, as `unit_string` does.
        if let Some(Some(h)) = self.type_name_strings.get(i)
            && self
                .heap
                .get(*h)
                .and_then(Cell::as_str)
                .and_then(Rope::as_leaf_bytes)
                == Some(name.as_bytes())
        {
            return *h;
        }
        let h = self.new_string(name);
        if self.type_name_strings.is_empty() {
            self.type_name_strings.resize(TYPE_NAMES.len(), None);
        }
        self.type_name_strings[i] = Some(h);
        h
    }

    /// [`unit_string`](Self::unit_string) when it allocates nothing: the
    /// interned string of a unit below 256 that is still the table's (as that
    /// function revalidates it). `None` otherwise.
    #[cfg_attr(not(all(feature = "jit", jit_native)), allow(dead_code))]
    pub(crate) fn interned_unit_string(&self, unit: u16) -> Option<Handle> {
        let i = usize::from(unit);
        if i >= 256 {
            return None;
        }
        let mut buf = [unit as u8, 0];
        let n = if i < 0x80 {
            1
        } else {
            char::from(unit as u8).encode_utf8(&mut buf).len()
        };
        let h = (*self.unit_strings.get(i)?)?;
        (self
            .heap
            .get(h)
            .and_then(Cell::as_str)
            .and_then(Rope::as_leaf_bytes)
            == Some(&buf[..n]))
        .then_some(h)
    }

    /// The string holding the single UTF-16 code unit `unit`. Units below 256
    /// come from the realm's interned table (see `unit_strings`), so a
    /// character loop allocates nothing after its first sight of each unit;
    /// any other unit (including a lone surrogate) gets a fresh cell.
    pub fn unit_string(&mut self, unit: u16) -> Handle {
        let i = usize::from(unit);
        if i < 256 {
            let mut buf = [unit as u8, 0];
            let n = if i < 0x80 {
                1
            } else {
                char::from(unit as u8).encode_utf8(&mut buf).len()
            };
            // Revalidated on every hit (a load and a short compare): the entry is
            // rooted by every production collection, but a bare `collect` with a
            // caller-chosen root set could free it and reuse the slot.
            if let Some(Some(h)) = self.unit_strings.get(i)
                && self
                    .heap
                    .get(*h)
                    .and_then(Cell::as_str)
                    .and_then(Rope::as_leaf_bytes)
                    == Some(&buf[..n])
            {
                return *h;
            }
            let h = self.heap.alloc(Cell::Str(Rope::from_bytes(&buf[..n])));
            if self.unit_strings.is_empty() {
                self.unit_strings.resize(256, None);
            }
            self.unit_strings[i] = Some(h);
            self.unit_bits[i] = NanBox::handle(h.to_raw()).to_bits();
            return h;
        }
        self.new_string_wtf8(crate::wtf8::from_utf16(&[unit]))
    }

    /// A string holding the UTF-16 code units `units`: one unit is the
    /// interned [`unit_string`](Self::unit_string); a short all-ASCII run is
    /// copied straight into an inline node; anything else is re-encoded to
    /// WTF-8 (pairing surrogates, keeping lone ones).
    pub fn new_string_units(&mut self, units: &[u16]) -> Handle {
        if let [u] = *units {
            return self.unit_string(u);
        }
        if units.len() <= crate::rope::SMALL_CAP {
            // Narrow and test for ASCII in one (vectorizable) pass.
            let mut buf = [0u8; crate::rope::SMALL_CAP];
            let mut any = 0u16;
            for (b, &u) in buf.iter_mut().zip(units) {
                *b = u as u8;
                any |= u;
            }
            if any < 0x80 {
                return self
                    .heap
                    .alloc(Cell::Str(Rope::from_bytes(&buf[..units.len()])));
            }
        }
        self.new_string_wtf8(crate::wtf8::from_utf16(units))
    }

    /// A new string of the ASCII bytes `bytes` (each one code unit).
    pub fn new_string_ascii(&mut self, bytes: &[u8]) -> Handle {
        debug_assert!(bytes.is_ascii());
        if let [b] = *bytes {
            return self.unit_string(u16::from(b));
        }
        let rope = if bytes.len() <= crate::rope::SMALL_CAP {
            Rope::from_bytes(bytes)
        } else {
            Rope::from_bytes_units(bytes, bytes.len())
        };
        self.heap.alloc(Cell::Str(rope))
    }

    /// The UTF-16 units `[start, end)` of the flat string `rope` (see
    /// [`Rope::slice_units`]), as a new string value. A non-ASCII string's
    /// scan resumes from the previous slice's start when that was of the
    /// same string at or before `start` (see `slice_cursor`), so `s.substring(i)` over increasing `i` stays linear.
    /// `None` when `rope` is not flat.
    pub fn new_string_slice(&mut self, rope: &Rope, start: usize, end: usize) -> Option<Handle> {
        let hint = match self.slice_cursor.as_deref() {
            Some((r, b, u)) if !rope.is_ascii() && r.ptr_eq(rope) => (*b, *u),
            _ => (0, 0),
        };
        let (out, (b, u)) = rope.slice_units_from(hint, start, end)?;
        if !rope.is_ascii() {
            match self.slice_cursor.as_deref_mut() {
                Some(c) => *c = (rope.clone(), b, u),
                None => self.slice_cursor = Some(alloc::boxed::Box::new((rope.clone(), b, u))),
            }
        }
        Some(self.heap.alloc(Cell::Str(out)))
    }

    /// The UTF-16 units `[start, end)` of the `Concat` rope `rope`, sliced by
    /// walking its tree rather than flattening it (see
    /// [`Rope::slice_units_tree`]). `None` (flatten and slice the flat string
    /// instead) for a rope short enough that flattening is cheap, a walk that
    /// would be long, or a rope already walked [`TREE_SLICE_REPEAT`] times in a
    /// row: a string sliced in a loop pays one flatten, after which every
    /// slice is O(1), rather than a walk per slice.
    pub fn new_string_slice_tree(
        &mut self,
        rope: &Rope,
        start: usize,
        end: usize,
    ) -> Option<Handle> {
        /// Below this many bytes a flatten costs about as much as a walk.
        const TREE_SLICE_MIN_LEN: usize = 1 << 16;
        if rope.len() < TREE_SLICE_MIN_LEN {
            return None;
        }
        match self.tree_slice.as_deref_mut() {
            Some((id, n)) if id.is(rope) => {
                if *n >= TREE_SLICE_REPEAT {
                    return None;
                }
                *n += 1;
            }
            Some(memo) => *memo = (rope.id(), 1),
            None => self.tree_slice = Some(alloc::boxed::Box::new((rope.id(), 1))),
        }
        let out = rope.slice_units_tree(start, end)?;
        Some(self.heap.alloc(Cell::Str(out)))
    }

    /// Whether a read of the `Concat` rope `rope` (a unit, a trim, an affix
    /// test) should walk its tree rather than flatten it: not for a short
    /// rope (flattening it costs about as much and makes every later read
    /// O(1)), nor for one already walked [`TREE_SLICE_REPEAT`] times in a row
    /// (a string read in a loop pays one flatten rather than a walk per
    /// read). Counts this walk. Shares the memo of
    /// [`new_string_slice_tree`](Realm::new_string_slice_tree).
    pub fn rope_walk_ok(&mut self, rope: &Rope) -> bool {
        /// Below this many bytes a flatten is cheap.
        const ROPE_WALK_MIN_LEN: usize = 1 << 10;
        if rope.len() < ROPE_WALK_MIN_LEN {
            return false;
        }
        match self.tree_slice.as_deref_mut() {
            Some((id, n)) if id.is(rope) => {
                if *n >= TREE_SLICE_REPEAT {
                    return false;
                }
                *n += 1;
            }
            Some(memo) => *memo = (rope.id(), 1),
            None => self.tree_slice = Some(alloc::boxed::Box::new((rope.id(), 1))),
        }
        true
    }

    /// Allocates a string value sharing `rope` (an `Rc` bump, no copy).
    pub fn new_string_from_rope(&mut self, rope: Rope) -> Handle {
        self.heap.alloc(Cell::Str(rope))
    }

    /// Allocates a string value from raw **WTF-8 bytes**, preserving any lone
    /// UTF-16 surrogates (DOMString semantics — see [`crate::wtf8`]). The common
    /// case (no surrogates) is byte-identical to [`Realm::new_string`].
    pub fn new_string_wtf8(&mut self, bytes: alloc::vec::Vec<u8>) -> Handle {
        self.heap.alloc(Cell::Str(Rope::from_wtf8(bytes)))
    }

    /// The string at `handle` as raw **WTF-8 bytes** (lossless — lone surrogates
    /// preserved), or `None` if it is not a string. Use this for surrogate-aware
    /// string operations; [`Realm::string_value`] is the lossy `String` form.
    #[must_use]
    pub fn string_bytes(&self, handle: Handle) -> Option<alloc::vec::Vec<u8>> {
        Some(self.heap.get(handle)?.as_str()?.materialize_bytes())
    }

    /// Appends the WTF-8 bytes (lossless) of the string at `handle` to `out`;
    /// `false` (nothing written) if it is not a string.
    /// The WTF-8 byte length of the string at `handle` (O(1); `None` when it
    /// is not a string). Builders compare it against the string length cap
    /// before appending.
    #[must_use]
    pub fn string_byte_len(&self, handle: Handle) -> Option<usize> {
        self.heap.get(handle).and_then(Cell::as_str).map(Rope::len)
    }

    pub fn append_string_bytes(&self, handle: Handle, out: &mut alloc::vec::Vec<u8>) -> bool {
        match self.heap.get(handle).and_then(Cell::as_str) {
            Some(r) => {
                r.append_bytes_to(out);
                true
            }
            None => false,
        }
    }

    /// The string at `handle` as a [`Rope`] handle — an `Rc` bump, not a copy.
    ///
    /// [`string_bytes`](Realm::string_bytes) materializes the whole string into a
    /// fresh `Vec` on every call, which makes an O(1) operation like
    /// `s.charCodeAt(0)` cost O(n) and a loop over a string O(n²). A caller that
    /// only needs to *read* the bytes can take this instead and borrow from the
    /// returned rope: it owns an `Rc` to the same nodes, so the borrow is
    /// independent of `self` and does not block the mutable use that follows.
    ///
    /// A flat string then costs nothing to read; only a `Concat` still has to be
    /// materialized (ROADMAP §5.0).
    #[must_use]
    pub fn string_rope(&self, handle: Handle) -> Option<Rope> {
        self.heap.get(handle)?.as_str().cloned()
    }

    /// The rope of the string at `handle` when it is already flat (a leaf)
    /// and `typeof` it is `"string"` — one cell lookup; `None` otherwise
    /// (the caller then takes the general steps: flattening, the
    /// function-marker check).
    #[inline]
    pub(crate) fn flat_plain_string_rope(&self, handle: Handle) -> Option<Rope> {
        match self.heap.get_hot(handle) {
            Some(Cell::Str(r))
                if r.as_leaf_bytes().is_some()
                    && !self.str_special
                    && builtins_fast::str_plain_on() =>
            {
                Some(r.clone())
            }
            _ => None,
        }
    }

    /// The UTF-16 code-unit length of the string at `handle` — JavaScript's
    /// `String.prototype.length` — or `None` if it is not a string.
    ///
    /// Memoized on the rope, so repeated reads are O(1). Computing it as
    /// `string_bytes(h).map(|b| wtf8::utf16_len(&b))` copies the whole string
    /// *and* rescans it every time, which made `for (i = 0; i < s.length; i++)`
    /// quadratic.
    #[must_use]
    pub fn string_utf16_len(&self, handle: Handle) -> Option<usize> {
        Some(self.heap.get(handle)?.as_str()?.utf16_len())
    }

    /// [`string_utf16_len`](Self::string_utf16_len) of a string cell that has
    /// no auxiliary property object (a plain string primitive); `None` for
    /// anything else.
    #[must_use]
    pub fn plain_string_utf16_len(&self, handle: Handle) -> Option<usize> {
        let s = self.heap.get(handle)?.as_str()?;
        if self.aux_props.contains_key(&handle.to_raw()) {
            return None;
        }
        Some(s.utf16_len())
    }

    /// Flattens a `Concat` rope at `handle` into a single leaf, in place.
    ///
    /// A rope makes concatenation O(1) but every *read* of a `Concat` has to
    /// walk and copy the tree, so repeated indexed reads of a `+=`-built string
    /// are quadratic. Collapsing the cell to a leaf on first read makes every
    /// later read O(1) and releases the interior nodes.
    ///
    /// Unobservable: a string value is immutable, and this replaces its
    /// representation with one holding identical bytes. Note this is a
    /// *cell-level* flatten — storing one flat copy — deliberately not a cache
    /// on each rope node, which costs O(n²) memory because every growth stage
    /// retains a full copy (tried and reverted; see ROADMAP §5.0).
    pub fn flatten_string(&mut self, handle: Handle) {
        let Some(rope) = self.heap.get(handle).and_then(Cell::as_str) else {
            return;
        };
        if rope.as_leaf_bytes().is_some() {
            return;
        }
        let flat = Rope::from_wtf8(rope.materialize_bytes());
        if let Some(Cell::Str(slot)) = self.heap.get_mut(handle) {
            *slot = flat;
        }
    }

    /// The UTF-16 code unit at index `i` of the string at `handle`, or `None` if
    /// the cell is not a string or `i` is past the end.
    ///
    /// Takes an O(1) path for the overwhelmingly common case — an all-ASCII flat
    /// leaf, where the unit index *is* the byte index. Otherwise the units have
    /// to be walked, since UTF-8 is variable width; that is what made
    /// `for (i…) c = s[i]` quadratic even after the per-call copy was removed.
    #[must_use]
    pub fn string_unit_at(&self, handle: Handle, i: usize) -> Option<u16> {
        let rope = self.heap.get(handle)?.as_str()?;
        if let Some(leaf) = rope.as_leaf_bytes() {
            if rope.is_ascii() {
                return leaf.get(i).map(|b| u16::from(*b));
            }
            return crate::wtf8::utf16_index(leaf, i);
        }
        crate::wtf8::utf16_index(&rope.materialize_bytes(), i)
    }

    /// The string at `handle` widened to UTF-16 code units — the subject form the
    /// regex matcher consumes — reusing the previous result when it is the same
    /// string. See [`regex_subject_units`](Realm::regex_subject_units) (the field)
    /// for why the identity test is sound and why the memo is one slot.
    ///
    /// `None` when the cell is not a string; the caller then coerces and
    /// transcodes without the memo (a non-string subject is a fresh string every
    /// call, so there would be nothing to reuse).
    pub fn regex_subject_units(
        &mut self,
        handle: Handle,
    ) -> Option<alloc::rc::Rc<alloc::vec::Vec<u16>>> {
        let rope = self.heap.get(handle)?.as_str()?.clone();
        if let Some((cached, units)) = &self.regex_subject_units
            && cached.ptr_eq(&rope)
        {
            return Some(alloc::rc::Rc::clone(units));
        }
        let bytes = rope.materialize_bytes();
        let units = alloc::rc::Rc::new(crate::wtf8::utf16_units(&bytes).collect());
        self.regex_subject_units = Some((rope, alloc::rc::Rc::clone(&units)));
        Some(units)
    }

    /// Borrows the WTF-8 bytes of the string at `handle` *without allocating* when
    /// it is an unconcatenated rope leaf (the common case), or `None` when the cell
    /// is not a string or the rope is a `Concat` tree (use [`Realm::string_bytes`]
    /// then). Read-only hot paths (equality, ordering, emptiness) take this fast
    /// path to avoid the owned `Vec` and lossy decode that the `String`-typed
    /// accessors incur.
    #[must_use]
    pub fn string_leaf_bytes(&self, handle: Handle) -> Option<&[u8]> {
        self.heap.get(handle)?.as_str()?.as_leaf_bytes()
    }

    /// Allocates a contiguous byte store (the backing of an `ArrayBuffer`) from
    /// engine-owned bytes and returns its handle.
    pub fn new_bytes(&mut self, data: alloc::vec::Vec<u8>) -> Handle {
        self.adjust_external_memory(data.len() as isize);
        self.heap
            .alloc(Cell::Bytes(crate::cell::ByteStore::Owned(data)))
    }

    /// Allocates the zeroed data block of a `SharedArrayBuffer` — a refcounted
    /// [`crate::cell::SharedBlock`] so the *same* bytes can also back an
    /// `ArrayBuffer` object in another agent's heap (see
    /// [`Realm::new_bytes_over_shared`]).
    pub fn new_shared_bytes(&mut self, len: usize) -> Handle {
        self.adjust_external_memory(len as isize);
        let block = alloc::sync::Arc::new(crate::cell::SharedBlock::zeroed(len));
        self.heap
            .alloc(Cell::Bytes(crate::cell::ByteStore::Shared(block)))
    }

    /// [`Realm::new_shared_bytes`] for a growable `SharedArrayBuffer`: the
    /// block reserves `max` bytes up front (a shared block never moves, see
    /// [`crate::cell::SharedBlock`]). `None` when that reservation fails.
    pub fn try_new_shared_bytes(&mut self, len: usize, max: usize) -> Option<Handle> {
        let block = alloc::sync::Arc::new(crate::cell::SharedBlock::try_new(len, max)?);
        self.adjust_external_memory(len as isize);
        Some(
            self.heap
                .alloc(Cell::Bytes(crate::cell::ByteStore::Shared(block))),
        )
    }

    /// Allocates a byte store over an *existing* shared data block — how a
    /// broadcast `SharedArrayBuffer` is re-materialized in the receiving agent's
    /// heap without copying its bytes.
    pub fn new_bytes_over_shared(
        &mut self,
        block: alloc::sync::Arc<crate::cell::SharedBlock>,
    ) -> Handle {
        self.heap
            .alloc(Cell::Bytes(crate::cell::ByteStore::Shared(block)))
    }

    /// A byte store showing the first `len` bytes of a growable shared data
    /// block, whatever it grows to later (a shared `WebAssembly.Memory`'s
    /// `buffer`: an old one keeps its length after the memory grows).
    pub fn new_bytes_over_shared_fixed(
        &mut self,
        block: alloc::sync::Arc<crate::cell::SharedBlock>,
        len: usize,
    ) -> Handle {
        let len = len.min(block.len());
        self.heap
            .alloc(Cell::Bytes(crate::cell::ByteStore::SharedFixed(block, len)))
    }

    /// Converts the engine-owned byte store at `handle` into a *shared* data
    /// block, preserving its bytes and its cell identity (so existing views stay
    /// valid). Used where an engine-owned buffer becomes a `SharedArrayBuffer`
    /// after the fact, e.g. `SharedArrayBuffer.prototype.slice`'s copy.
    pub fn make_bytes_shared(&mut self, handle: Handle) {
        let data = match self.heap.get(handle) {
            Some(Cell::Bytes(crate::cell::ByteStore::Owned(v))) => v.clone(),
            _ => return,
        };
        self.adjust_external_memory(data.len() as isize);
        let block = alloc::sync::Arc::new(crate::cell::SharedBlock::from_vec(data));
        if let Some(cell) = self.heap.get_mut(handle) {
            *cell = Cell::Bytes(crate::cell::ByteStore::Shared(block));
        }
    }

    /// The shared data block backing the byte store at `handle`, if it is one.
    #[must_use]
    pub fn shared_block_at(
        &self,
        handle: Handle,
    ) -> Option<alloc::sync::Arc<crate::cell::SharedBlock>> {
        match self.heap.get(handle) {
            Some(Cell::Bytes(store)) => store.shared().map(|(b, _)| b.clone()),
            _ => None,
        }
    }

    /// Allocates a byte store that wraps an external, caller-owned region
    /// zero-copy (e.g. IPC shared memory). The engine reads/writes the region in
    /// place and runs `free` (if any) when the cell is collected.
    ///
    /// # Safety
    /// `ptr` must be non-null and valid for reads and writes of `len` bytes until
    /// `free` is invoked (or, if `free` is `None`, for the realm's lifetime). See
    /// [`crate::cell::ByteStore::external`].
    #[allow(unsafe_code)]
    pub unsafe fn wrap_external_bytes(
        &mut self,
        ptr: *mut u8,
        len: usize,
        free: Option<crate::cell::ExternFree>,
    ) -> Handle {
        // SAFETY: forwarded to the caller's contract on `wrap_external_bytes`.
        #[allow(unsafe_code)]
        let store = unsafe { crate::cell::ByteStore::external(ptr, len, free) };
        self.adjust_external_memory(len as isize);
        self.heap.alloc(Cell::Bytes(store))
    }

    /// A read view of the byte store at `handle`, if it is one.
    #[must_use]
    pub fn bytes_at(&self, handle: Handle) -> Option<crate::cell::BytesRef<'_>> {
        self.heap.get(handle).and_then(Cell::as_bytes)
    }

    /// A mutable view of the byte store at `handle`, if it is one.
    pub fn bytes_at_mut(&mut self, handle: Handle) -> Option<crate::cell::BytesMut<'_>> {
        self.heap
            .get_mut(handle)
            .and_then(Cell::as_byte_store_mut)
            .map(crate::cell::ByteStore::view_mut)
    }

    /// The byte store at `handle` as a slice when it is not a shared block
    /// (`None` for a shared one, or a non-store): the fast paths that read a
    /// slice in place, which leave shared memory to [`Realm::bytes_at`].
    #[must_use]
    pub fn plain_bytes_at(&self, handle: Handle) -> Option<&[u8]> {
        match self.heap.get(handle)? {
            Cell::Bytes(b) => b.plain(),
            _ => None,
        }
    }

    /// [`Realm::plain_bytes_at`], mutable.
    pub fn plain_bytes_at_mut(&mut self, handle: Handle) -> Option<&mut [u8]> {
        self.heap
            .get_mut(handle)
            .and_then(Cell::as_byte_store_mut)
            .and_then(crate::cell::ByteStore::plain_mut)
    }

    /// Resizes an owned byte store to `new_len` (zero-filling on growth). No-op
    /// for an external store (returns `false`); returns `true` on success.
    pub fn bytes_resize(&mut self, handle: Handle, new_len: usize) -> bool {
        match self.heap.get_mut(handle).and_then(Cell::as_byte_store_mut) {
            Some(crate::cell::ByteStore::Owned(v)) => {
                v.resize(new_len, 0);
                true
            }
            // A growable `SharedArrayBuffer`: resize the shared block in place, so
            // every agent's view of it grows together.
            Some(crate::cell::ByteStore::Shared(b)) => b.grow(new_len),
            _ => false,
        }
    }

    /// Exchanges the contents of the engine-owned byte store at `handle` with
    /// `other`, zero-copy. Used by the WebAssembly boundary to lend a
    /// `WebAssembly.Memory`'s bytes to the wasm store for the duration of a
    /// call. Returns `false` (and changes nothing) for a shared or external
    /// store.
    pub fn swap_owned_bytes(&mut self, handle: Handle, other: &mut alloc::vec::Vec<u8>) -> bool {
        match self.heap.get_mut(handle).and_then(Cell::as_byte_store_mut) {
            Some(crate::cell::ByteStore::Owned(v)) => {
                core::mem::swap(v, other);
                true
            }
            _ => false,
        }
    }

    /// The length of the byte store at `handle`, if it is one.
    #[must_use]
    pub fn bytes_len(&self, handle: Handle) -> Option<usize> {
        self.bytes_at(handle).map(|b| b.len())
    }

    /// Allocates a typed-array *view* — a [`Cell::TypedArray`] over the bytes at
    /// `buffer` starting at `byte_offset`, spanning `length` elements of `kind`.
    /// The view owns no element storage; reads/writes go through the shared bytes.
    /// `array_buffer` is the `[[ViewedArrayBuffer]]` object the view was created
    /// over — `.buffer` returns it directly (so it is stable and shared).
    pub fn new_typed_array(
        &mut self,
        buffer: Handle,
        array_buffer: Handle,
        byte_offset: usize,
        length: usize,
        kind: u8,
    ) -> Handle {
        // (A buffer is immutable from its creation on: the view's flag is
        // fixed here.)
        let immutable = self.buffer_is_immutable(array_buffer);
        self.heap.alloc(Cell::TypedArray {
            buffer,
            array_buffer,
            byte_offset,
            length,
            kind,
            shared_tracking: false,
            immutable,
        })
    }

    /// Whether the `ArrayBuffer` object `buf` is immutable
    /// (`transferToImmutable` / `sliceToImmutable`).
    fn buffer_is_immutable(&self, buf: Handle) -> bool {
        self.get_property(buf, crate::nbexec::ARRAY_BUFFER_IMMUTABLE)
            .is_some()
    }

    /// Whether the typed-array view `handle` is over an immutable buffer
    /// (no element store may write through it).
    #[must_use]
    #[inline]
    pub fn typed_immutable(&self, handle: Handle) -> bool {
        self.heap.get(handle).is_some_and(Cell::typed_immutable)
    }

    /// [`new_typed_array`](Self::new_typed_array) with `[[Prototype]]`
    /// `proto` — what [`set_native_proto`](Self::set_native_proto) of the
    /// fresh view records, without finding the cell again for each step.
    pub fn new_typed_array_with_proto(
        &mut self,
        buffer: Handle,
        array_buffer: Handle,
        byte_offset: usize,
        length: usize,
        kind: u8,
        proto: Handle,
    ) -> Handle {
        let view = self.new_typed_array(buffer, array_buffer, byte_offset, length, kind);
        if self.watched_cells.contains_key(&view.to_raw()) {
            crate::object::bump_proto_epoch();
        }
        self.note_typed_proto(view, Some(proto));
        self.native_protos.insert(view.to_raw(), proto);
        self.gc_side_log.push(view.to_raw());
        view
    }

    /// The `[[ViewedArrayBuffer]]` object handle of the typed-array view at
    /// `handle`, if it is one. This is the `ArrayBuffer` object `.buffer` returns.
    #[must_use]
    pub fn typed_array_object(&self, handle: Handle) -> Option<Handle> {
        self.heap.get(handle)?.typed_array_object()
    }

    /// Whether an ordinary `[[Get]]` of `key` (`buffer`/`byteLength`/`byteOffset`/
    /// `length`) on the typed array `handle` reaches the built-in
    /// `%TypedArray%.prototype` getter for that key: the view has no own `key`
    /// (`Object.defineProperty(ta, "length", …)` makes one), and the first
    /// prototype holding `key` holds it as an accessor whose getter is the
    /// `N_TYPED_ARRAY_ACCESSOR` bound native carrying `key` (a concrete prototype
    /// may shadow it, and the accessor itself is configurable). Engine fast paths that
    /// answer such a read from the view's internal slots check this first; a
    /// `false` means "do the ordinary property lookup".
    #[must_use]
    pub fn typed_accessor_intact(&self, handle: Handle, key: &str) -> bool {
        // A typed array's own named properties live in its auxiliary object.
        if let Some(aux) = self.aux_props.get(&handle.to_raw())
            && self
                .heap
                .get(*aux)
                .and_then(Cell::as_object)
                .is_none_or(|o| o.contains(key) || o.accessor(key).is_some())
        {
            return false;
        }
        let proto = self.object_proto(handle);
        // The hot `ta.length`: a chain proved intact before, unchanged since.
        let stamp = if key == "length" {
            proto.and_then(|p| self.typed_length_stamp(p))
        } else {
            None
        };
        if stamp.is_some() && self.typed_length_memo.get() == stamp {
            return true;
        }
        let holder = self.chain_builtin_getter(proto, key, crate::nbexec::N_TYPED_ARRAY_ACCESSOR);
        // Memoize only the common two-link chain (concrete prototype, then the
        // holder `%TypedArray%.prototype`) the stamp describes.
        if let Some(h) = holder
            && let Some(st) = stamp
            && st.1 == h.to_raw()
        {
            self.typed_length_memo.set(stamp);
        }
        holder.is_some()
    }

    /// Whether `[[Get]]` of `key` on `handle` (any object) reaches the built-in
    /// accessor whose getter is the `getter_id` bound native carrying `key`
    /// (e.g. `get ArrayBuffer.prototype.byteLength`), or the `getter_id` native
    /// (`get Map.prototype.size`): `handle` has no own `key`
    /// and the first prototype holding it holds that accessor. See
    /// [`typed_accessor_intact`](Realm::typed_accessor_intact).
    #[must_use]
    pub fn builtin_accessor_intact(&self, handle: Handle, key: &str, getter_id: u16) -> bool {
        !self.has_own(handle, key)
            && self
                .chain_builtin_getter(self.object_proto(handle), key, getter_id)
                .is_some()
    }

    /// Walks the `[[Prototype]]` chain from `start` for the first object holding
    /// `key`, and returns it when it holds `key` as an accessor whose getter is
    /// the `getter_id` bound native carrying `key` (or the `getter_id` plain
    /// native). Only ordinary objects are
    /// walked: anything else on the chain (a proxy, a typed array, an exotic
    /// cell) yields `None`, leaving the read to the ordinary lookup.
    fn chain_builtin_getter(
        &self,
        start: Option<Handle>,
        key: &str,
        getter_id: u16,
    ) -> Option<Handle> {
        let mut cur = start;
        while let Some(p) = cur {
            let o = self.heap.get(p)?.as_object()?;
            if let Some((getter, _)) = o.accessor(key) {
                let g = Handle::from_raw(getter.as_handle()?);
                // A plain native getter has an id of its own (`get Map.prototype.size`).
                if self.native_at(g) == Some(getter_id) {
                    return Some(p);
                }
                let (id, name) = self.bound_native_at(g)?;
                let named = self
                    .heap
                    .get(name)
                    .and_then(Cell::as_str)
                    .and_then(Rope::as_leaf_bytes)
                    == Some(key.as_bytes());
                return (id == getter_id && named).then_some(p);
            }
            if o.contains(key) {
                return None;
            }
            cur = o.proto();
        }
        None
    }

    /// The [`typed_length_memo`](Realm::typed_length_memo) stamp of a typed
    /// array whose `[[Prototype]]` is `proto`, when `proto` and its own
    /// prototype are ordinary objects.
    fn typed_length_stamp(&self, proto: Handle) -> Option<TypedLengthStamp> {
        let o = self.heap.get(proto)?.as_object()?;
        let tap = o.proto()?;
        let t = self.heap.get(tap)?.as_object()?;
        Some((
            proto.to_raw(),
            tap.to_raw(),
            o.key_epoch(),
            t.key_epoch(),
            self.cell_swaps,
        ))
    }

    /// Whether the view at `handle` is over a Shared Data Block.
    fn typed_over_shared(&self, handle: Handle) -> bool {
        self.heap
            .get(handle)
            .and_then(Cell::as_typed_array)
            .and_then(|v| self.heap.get(v.0))
            .is_some_and(|c| matches!(c, Cell::Bytes(crate::cell::ByteStore::Shared(_))))
    }

    /// The typed-array view at `handle` as `(buffer, byte_offset, length,
    /// kind)`, if it is one ([`Cell::as_typed_array`]), with the current
    /// length of a length-tracking view over a growable shared buffer:
    /// another agent may have grown it since this one last looked, and a
    /// shared buffer's byte length is read afresh (`ArrayBufferByteLength`).
    #[must_use]
    pub(crate) fn typed_view(&self, handle: Handle) -> Option<(Handle, usize, usize, u8)> {
        let (buffer, off, len, kind) = self.heap.get(handle)?.as_typed_array()?;
        if !self.shared_tracking
            || !self.length_tracking_views.contains(&handle.to_raw())
            || !self.typed_over_shared(handle)
        {
            return Some((buffer, off, len, kind));
        }
        let cur = self.bytes_len(buffer).unwrap_or(0);
        Some((
            buffer,
            off,
            cur.saturating_sub(off) / typed_elem_size(kind),
            kind,
        ))
    }

    /// Brings the `length` a length-tracking view over a growable shared
    /// buffer keeps in its cell up to the buffer's current length (see
    /// [`Realm::mark_length_tracking`]): what compiled code's inline
    /// element accesses are bounded by. A no-op for any other view.
    fn sync_typed_len(&mut self, handle: Handle) {
        if !self.shared_tracking {
            return;
        }
        if let Some((_, _, len, _)) = self.typed_view(handle) {
            self.set_typed_length(handle, len);
        }
    }

    /// The element count of the typed-array view at `handle`, if it is one.
    #[must_use]
    pub fn typed_len(&self, handle: Handle) -> Option<usize> {
        let (_, _, l, _) = self.typed_view(handle)?;
        // An out-of-bounds fixed-length view (resizable buffer shrank below its
        // extent) reports length 0 — its `.length`, iteration count, and index
        // bounds all collapse to empty until the buffer is grown back.
        if self.typed_array_out_of_bounds(handle) {
            return Some(0);
        }
        Some(l)
    }

    /// The element-kind index of the typed-array view at `handle`, if it is one.
    #[must_use]
    pub fn typed_kind(&self, handle: Handle) -> Option<u8> {
        self.heap
            .get(handle)?
            .as_typed_array()
            .map(|(_, _, _, k)| k)
    }

    /// The backing `ArrayBuffer`'s bytes handle of the typed-array view at
    /// `handle`, if it is one.
    #[must_use]
    pub fn typed_buffer(&self, handle: Handle) -> Option<Handle> {
        self.heap.get(handle)?.as_typed_array().map(|(b, ..)| b)
    }

    /// The byte offset of the typed-array view at `handle`, if it is one.
    #[must_use]
    pub fn typed_byte_offset(&self, handle: Handle) -> Option<usize> {
        self.heap
            .get(handle)?
            .as_typed_array()
            .map(|(_, o, _, _)| o)
    }

    /// Rebinds the backing-buffer handle of the typed-array view at `handle` (used
    /// by snapshot restore's second pass, after every cell's handle exists).
    /// No-op for a non-view.
    pub fn set_typed_buffer(&mut self, handle: Handle, new_buffer: Handle) {
        if let Some(Cell::TypedArray { buffer, .. }) = self.heap.get_mut(handle) {
            *buffer = new_buffer;
        }
    }

    /// Rebinds the `[[ViewedArrayBuffer]]` object handle of the view at `handle`
    /// (used by snapshot restore's second pass). No-op for a non-view.
    pub fn set_typed_array_object(&mut self, handle: Handle, new_obj: Handle) {
        let imm = self.buffer_is_immutable(new_obj);
        if let Some(Cell::TypedArray {
            array_buffer,
            immutable,
            ..
        }) = self.heap.get_mut(handle)
        {
            *array_buffer = new_obj;
            *immutable = imm;
        }
    }

    /// `view[i]` — decodes element `i` from the shared bytes, or `undefined` for
    /// an out-of-range index. `None` if `handle` is not a typed-array view. A
    /// `BigInt64Array`/`BigUint64Array` element decodes to a freshly allocated
    /// `BigInt` (hence `&mut self`).
    pub fn typed_get(&mut self, handle: Handle, i: usize) -> Option<NanBox> {
        if let Some(v) = self.typed_get_fast(handle, i) {
            return Some(v);
        }
        self.sync_typed_len(handle);
        let (buffer, byte_offset, length, kind) = self.typed_view(handle)?;
        // A fixed-length view whose resizable buffer shrank below its extent is
        // out of bounds: every integer-indexed read is `undefined` (IsValidInteger
        // Index is false), per spec — never a decoded zero from the truncated bytes.
        if i >= length || self.typed_array_out_of_bounds(handle) {
            return Some(NanBox::undefined());
        }
        let size = typed_elem_size(kind);
        // Checked offset math: `byte_offset + i*size` cannot overflow for an
        // in-range `i`, but compute defensively so a corrupt view never wraps.
        let start = i.checked_mul(size).and_then(|o| byte_offset.checked_add(o));
        let bytes = self.bytes_at(buffer)?;
        let mut buf = [0u8; 8];
        let slice: &[u8] = match start {
            Some(s) if bytes.read(s, &mut buf[..size]) => &buf[..size],
            _ => &[],
        };
        if is_bigint_kind(kind) {
            let big = decode_bigint_element(kind, slice);
            return Some(NanBox::handle(self.new_bigint(big).to_raw()));
        }
        Some(NanBox::number(decode_typed_element(kind, slice)))
    }

    /// `view[i] = value` — coerces `value` to the view's element kind and encodes
    /// it into the shared bytes. A write past the view's length is ignored (typed
    /// arrays are fixed-length). Returns `false` if `handle` is not a view.
    /// A view over an immutable buffer writes nothing (callers that must
    /// throw for it check [`typed_immutable`](Self::typed_immutable) first).
    pub fn typed_set(&mut self, handle: Handle, i: usize, value: NanBox) -> bool {
        if let Some(n) = value.as_number()
            && self.typed_set_fast(handle, i, n)
        {
            return true;
        }
        if self.typed_immutable(handle) {
            return true;
        }
        self.sync_typed_len(handle);
        let Some((buffer, byte_offset, length, kind)) = self.typed_view(handle) else {
            return false;
        };
        if i >= length {
            return true; // out-of-bounds typed-array write is a silent no-op
        }
        let (enc, enc_len) = if is_bigint_kind(kind) {
            // A BigInt element: the value must be a BigInt (the interpreter has
            // already applied ToBigInt and thrown for a Number). A non-BigInt
            // reaching here is rejected rather than silently written.
            let Some(big) = value
                .as_handle()
                .map(Handle::from_raw)
                .and_then(|h| self.bigint_at(h))
            else {
                return false;
            };
            (encode_bigint_element(&big), 8)
        } else {
            let n = self.to_number(value);
            encode_typed_element(kind, coerce_typed(u16::from(kind), n))
        };
        let size = typed_elem_size(kind);
        // Checked offset math: never wrap (debug panic / silent corruption) on a
        // pathological index `i`.
        let Some(start) = i.checked_mul(size).and_then(|o| byte_offset.checked_add(o)) else {
            return true;
        };
        if let Some(mut bytes) = self.bytes_at_mut(buffer) {
            // Only the in-bounds prefix of the element is written.
            let fit = bytes.len().saturating_sub(start).min(enc_len);
            bytes.write(start, &enc[..fit]);
        }
        true
    }

    /// One indivisible access to element `i` of the integer view `handle`
    /// (`Atomics.*`): `f` maps the element's old raw bits (little-endian,
    /// zero-extended) to the new ones, `None` writing nothing. On a shared
    /// buffer this is a sequentially consistent read-modify-write of the
    /// block, atomic with respect to every other thread
    /// ([`crate::cell::SharedBlock::atomic_rmw`]; `f` may run more than
    /// once); otherwise a plain read and write. Returns the old bits, or
    /// `None` for a non-view or an element outside the buffer.
    pub fn typed_atomic_rmw(
        &mut self,
        handle: Handle,
        i: usize,
        mut f: impl FnMut(u64) -> Option<u64>,
    ) -> Option<u64> {
        let (buffer, byte_offset, _, kind) = self.typed_view(handle)?;
        let size = typed_elem_size(kind);
        let at = i.checked_mul(size)?.checked_add(byte_offset)?;
        match self.bytes_at_mut(buffer)? {
            crate::cell::BytesMut::Shared(b, n) => {
                if at.checked_add(size)? > n {
                    return None;
                }
                b.atomic_rmw(at, size, f)
            }
            crate::cell::BytesMut::Plain(s) => {
                let slot = s.get_mut(at..at.checked_add(size)?)?;
                let mut raw = [0u8; 8];
                raw[..size].copy_from_slice(slot);
                let old = u64::from_le_bytes(raw);
                if let Some(new) = f(old) {
                    slot.copy_from_slice(&new.to_le_bytes()[..size]);
                }
                Some(old)
            }
        }
    }

    /// `Atomics.load` of element `i` of the integer view `handle`: its raw
    /// bits (little-endian, zero-extended), read with sequential consistency
    /// from a shared buffer. `None` as for [`Realm::typed_atomic_rmw`].
    pub fn typed_atomic_load(&self, handle: Handle, i: usize) -> Option<u64> {
        let (buffer, byte_offset, _, kind) = self.typed_view(handle)?;
        let size = typed_elem_size(kind);
        let at = i.checked_mul(size)?.checked_add(byte_offset)?;
        match self.bytes_at(buffer)? {
            crate::cell::BytesRef::Shared(b, n) => b
                .atomic_load(at, size)
                .filter(|_| at.checked_add(size).is_some_and(|e| e <= n)),
            plain => {
                let mut raw = [0u8; 8];
                plain
                    .read(at, &mut raw[..size])
                    .then(|| u64::from_le_bytes(raw))
            }
        }
    }

    /// Bulk `view[start..end] = value` (`TypedArray.prototype.fill`). Resolves the
    /// view geometry **once**, encodes `value` once, then writes the repeating
    /// element pattern in a tight loop over a single borrow of the backing bytes —
    /// no per-element heap lookup or `Vec` allocation. `start`/`end` are clamped to
    /// the view length. No-op if `handle` is not a view.
    pub fn typed_fill_range(&mut self, handle: Handle, value: NanBox, start: usize, end: usize) {
        let Some((buffer, byte_offset, length, kind)) = self.typed_view(handle) else {
            return;
        };
        let size = typed_elem_size(kind);
        let (enc, enc_len) = if is_bigint_kind(kind) {
            // A BigInt-element fill: the value is a BigInt (already ToBigInt'd by
            // the interpreter). A non-BigInt is a no-op (the interpreter throws
            // before calling).
            let Some(big) = value
                .as_handle()
                .map(Handle::from_raw)
                .and_then(|h| self.bigint_at(h))
            else {
                return;
            };
            (encode_bigint_element(&big), 8)
        } else {
            let n = self.to_number(value);
            encode_typed_element(kind, coerce_typed(u16::from(kind), n))
        };
        let pat = &enc[..enc_len];
        let start = start.min(length);
        let end = end.min(length);
        if start >= end {
            return;
        }
        // `byte_offset + end*size` is the highest byte touched; clamp the loop to
        // the live byte slice so a stale view never writes out of bounds.
        let Some(base) = byte_offset.checked_add(start * size) else {
            return;
        };
        if let Some(mut bytes) = self.bytes_at_mut(buffer) {
            if let Some(plain) = bytes.plain_mut() {
                let mut off = base;
                for _ in start..end {
                    if let Some(slot) = plain.get_mut(off..off + size) {
                        slot.copy_from_slice(pat);
                    }
                    off += size;
                }
            } else {
                // Shared memory: one race-safe write per element (a fill is
                // not atomic, but each element is written whole).
                let mut off = base;
                for _ in start..end {
                    bytes.write(off, pat);
                    off += size;
                }
            }
        }
    }

    /// Bulk `view.copyWithin(dst, src, count)`: copies `count` elements of the same
    /// width within the view's backing bytes via a raw `copy_within` (handles
    /// overlap correctly), resolving the view geometry once. `dst`/`src`/`count`
    /// are clamped to the view length. No-op if `handle` is not a view.
    pub fn typed_copy_within(&mut self, handle: Handle, dst: usize, src: usize, count: usize) {
        let Some((buffer, byte_offset, length, kind)) = self.typed_view(handle) else {
            return;
        };
        let size = typed_elem_size(kind);
        // Clamp the element count so neither range exceeds the view length.
        let count = count
            .min(length.saturating_sub(dst))
            .min(length.saturating_sub(src));
        if count == 0 {
            return;
        }
        let (Some(src_byte), Some(dst_byte), Some(byte_count)) = (
            byte_offset.checked_add(src * size),
            byte_offset.checked_add(dst * size),
            count.checked_mul(size),
        ) else {
            return;
        };
        if let Some(mut bytes) = self.bytes_at_mut(buffer) {
            bytes.copy_within(src_byte, dst_byte, byte_count);
        }
    }

    /// Bulk `view[offset + j] = values[j]` for `TypedArray.prototype.set` /
    /// constructor write-backs from a numeric source. ToNumber-coerces each value
    /// up front (which may run user `valueOf`), then writes the encoded elements in
    /// a single borrow of the backing bytes. Out-of-range slots are skipped. No-op
    /// if `handle` is not a view.
    pub fn typed_set_from_numbers(&mut self, handle: Handle, offset: usize, values: &[NanBox]) {
        let Some((.., kind)) = self.typed_view(handle) else {
            return;
        };
        if is_bigint_kind(kind) {
            // BigInt-element write-through: each source value must already be a
            // BigInt (the interpreter applies ToBigInt and throws for a Number
            // before calling). Pre-extract the low-64-bit encodings, then write
            // them in one borrow of the backing bytes. A non-BigInt slot is left
            // unwritten.
            let encs: Vec<Option<[u8; 8]>> = values
                .iter()
                .map(|&v| {
                    v.as_handle()
                        .map(Handle::from_raw)
                        .and_then(|h| self.bigint_at(h))
                        .map(|b| encode_bigint_element(&b))
                })
                .collect();
            let Some((buffer, byte_offset, length, _)) = self.typed_view(handle) else {
                return;
            };
            if let Some(mut bytes) = self.bytes_at_mut(buffer) {
                for (j, enc) in encs.iter().enumerate() {
                    let i = offset + j;
                    if i >= length {
                        break;
                    }
                    let Some(enc) = enc else { continue };
                    let Some(start) = i.checked_mul(8).and_then(|o| byte_offset.checked_add(o))
                    else {
                        break;
                    };
                    bytes.write(start, enc);
                }
            }
            return;
        }
        // ToNumber first (may call user code / resize the buffer); collect plain
        // f64s so the subsequent byte write needs only one immutable conversion.
        let nums: Vec<f64> = values.iter().map(|&v| self.to_number(v)).collect();
        // Re-resolve geometry after coercion (a `valueOf` could have detached or
        // resized the buffer).
        let Some((buffer, byte_offset, length, _)) = self.typed_view(handle) else {
            return;
        };
        let size = typed_elem_size(kind);
        if let Some(mut bytes) = self.bytes_at_mut(buffer) {
            for (j, &num) in nums.iter().enumerate() {
                let i = offset + j;
                if i >= length {
                    break;
                }
                let (enc, enc_len) = encode_typed_element(kind, coerce_typed(u16::from(kind), num));
                let Some(start) = i.checked_mul(size).and_then(|o| byte_offset.checked_add(o))
                else {
                    break;
                };
                bytes.write(start, &enc[..enc_len]);
            }
        }
    }

    /// Fast path for `dst.set(src)` when both are the **same element kind**: copies
    /// the raw source bytes into the destination at element `offset` (handling
    /// overlap when they share a backing buffer), skipping the
    /// decode→ToNumber→re-encode round-trip. Returns `false` (caller falls back to
    /// the generic path) if either is not a view, the kinds differ, or the copy
    /// would not fit. `offset + src.len() <= dst.len()` must already hold.
    pub fn typed_set_same_kind(&mut self, dst: Handle, src: Handle, offset: usize) -> bool {
        let Some(slen) = self.typed_view(src).map(|t| t.2) else {
            return false;
        };
        // `SetTypedArrayFromTypedArray` *clones* the source buffer when the two
        // views share one, so an overlapping `set` behaves as a move.
        self.typed_copy_same_kind_impl(dst, offset, src, 0, slen, true)
    }

    /// Copies `count` elements from `src[src_index..]` into `dst[dst_index..]` at
    /// the **byte** level, when both views have the same element kind. This is the
    /// spec's "the transfer must be performed in a manner that preserves the
    /// bit-level encoding of the source data" rule (`%TypedArray%.prototype.slice`
    /// and `.set` with a same-type source): a `decode → NanBox → encode` round-trip
    /// would canonicalize a NaN's payload, which is observable through an aliasing
    /// integer view. Returns `false` (caller falls back to the element-wise path)
    /// if either handle is not a view, the kinds differ, or the ranges do not fit.
    ///
    /// Overlap inside one buffer follows `slice`'s spec loop — a **forward,
    /// byte-by-byte** copy, which smears the source when the destination starts
    /// later (a species constructor handing back a view over the same buffer at a
    /// higher offset is exactly that case) rather than behaving as a `memmove`.
    pub fn typed_copy_same_kind(
        &mut self,
        dst: Handle,
        dst_index: usize,
        src: Handle,
        src_index: usize,
        count: usize,
    ) -> bool {
        self.typed_copy_same_kind_impl(dst, dst_index, src, src_index, count, false)
    }

    /// Shared body of [`Self::typed_copy_same_kind`] and
    /// [`Self::typed_set_same_kind`]. `memmove` selects the overlap rule for a
    /// shared backing buffer: `true` moves the range (the source is conceptually
    /// cloned first), `false` copies byte-by-byte forward.
    fn typed_copy_same_kind_impl(
        &mut self,
        dst: Handle,
        dst_index: usize,
        src: Handle,
        src_index: usize,
        count: usize,
        memmove: bool,
    ) -> bool {
        let (Some((dbuf, doff, dlen, dkind)), Some((sbuf, soff, slen, skind))) =
            (self.typed_view(dst), self.typed_view(src))
        else {
            return false;
        };
        if dkind != skind
            || dst_index.checked_add(count).is_none_or(|e| e > dlen)
            || src_index.checked_add(count).is_none_or(|e| e > slen)
        {
            return false;
        }
        let size = typed_elem_size(dkind);
        let (Some(dst_byte), Some(src_byte), Some(byte_count)) = (
            dst_index
                .checked_mul(size)
                .and_then(|o| doff.checked_add(o)),
            src_index
                .checked_mul(size)
                .and_then(|o| soff.checked_add(o)),
            count.checked_mul(size),
        ) else {
            return false;
        };
        if dbuf == sbuf {
            if let Some(mut bytes) = self.bytes_at_mut(dbuf) {
                let hi = src_byte.max(dst_byte) + byte_count;
                if hi <= bytes.len() {
                    if memmove {
                        bytes.copy_within(src_byte, dst_byte, byte_count);
                    } else if let Some(bytes) = bytes.plain_mut() {
                        for i in 0..byte_count {
                            bytes[dst_byte + i] = bytes[src_byte + i];
                        }
                    } else {
                        let mut b = [0u8; 1];
                        for i in 0..byte_count {
                            bytes.as_ref().read(src_byte + i, &mut b);
                            bytes.write(dst_byte + i, &b);
                        }
                    }
                }
            }
            return true;
        }
        // Distinct buffers: read the source range, then write it to the dest.
        let Some(chunk) = self
            .bytes_at(sbuf)
            .and_then(|b| b.to_vec(src_byte, byte_count))
        else {
            return false;
        };
        if let Some(mut bytes) = self.bytes_at_mut(dbuf) {
            bytes.write(dst_byte, &chunk);
        }
        true
    }

    /// The decoded elements of the typed-array view at `handle` as an owned
    /// vector, or `None` if it is not a view. `BigInt64Array`/`BigUint64Array`
    /// elements decode to freshly allocated `BigInt`s (hence `&mut self`).
    pub fn typed_elements(&mut self, handle: Handle) -> Option<Vec<NanBox>> {
        let (buffer, byte_offset, _len, kind) = self.typed_view(handle)?;
        // Use the *effective* element count (0 for an out-of-bounds view whose
        // resizable buffer shrank below its extent/offset), not the stored
        // `[[ArrayLength]]`, so every reader (iteration, spread, generic
        // `Array.prototype` methods, JSON, …) observes the collapsed length.
        let length = self.typed_len(handle)?;
        let size = typed_elem_size(kind);
        if is_bigint_kind(kind) {
            // Decode the raw BigInts first (immutable borrow of the bytes), then
            // allocate each on the heap (needs `&mut self`).
            let bytes = self.bytes_at(buffer)?;
            let bigs: Vec<crate::bignum::BigInt> = (0..length)
                .map(|i| {
                    let mut buf = [0u8; 8];
                    let start = byte_offset + i * size;
                    let slice: &[u8] = if bytes.read(start, &mut buf[..size]) {
                        &buf[..size]
                    } else {
                        &[]
                    };
                    decode_bigint_element(kind, slice)
                })
                .collect();
            return Some(
                bigs.into_iter()
                    .map(|b| NanBox::handle(self.new_bigint(b).to_raw()))
                    .collect(),
            );
        }
        let bytes = self.bytes_at(buffer)?;
        Some(
            (0..length)
                .map(|i| {
                    let mut buf = [0u8; 8];
                    let start = byte_offset + i * size;
                    let slice: &[u8] = if bytes.read(start, &mut buf[..size]) {
                        &buf[..size]
                    } else {
                        &[]
                    };
                    NanBox::number(decode_typed_element(kind, slice))
                })
                .collect(),
        )
    }

    /// The elements of an array **or** typed-array view at `handle` as an owned
    /// vector. Unifies the read path so callers (iteration, spread, array
    /// methods, JSON, …) treat both alike. `None` for any other cell.
    pub fn elements_vec(&mut self, handle: Handle) -> Option<Vec<NanBox>> {
        if let Some(a) = self.array_elements(handle) {
            return Some(a.to_vec());
        }
        self.typed_elements(handle)
    }

    /// Whether `handle` is an array **or** a typed-array view — the values that
    /// support indexed element access and a `length`.
    #[must_use]
    pub fn is_array_like(&self, handle: Handle) -> bool {
        self.is_array(handle) || self.typed_len(handle).is_some()
    }

    /// Whether `handle` is a plausible target for a *generic* `Array.prototype`
    /// method applied via `.call`/`.apply` (or inherited through an array
    /// prototype) — i.e. an ordinary object-ish value whose `length`/indexed
    /// properties should be read array-like. This is every heap object **except**
    /// a real `Array` (its own fast path), a typed array, a `Map`/`Set`, a
    /// `Promise`, and the bare `Symbol`/`BigInt`/string/bytes primitives.
    /// `Object`, `Function`, `Date`, `RegExp`, primitive wrappers, `arguments`,
    /// and proxies all qualify.
    #[must_use]
    pub fn is_generic_array_like_target(&self, handle: Handle) -> bool {
        let Some(cell) = self.heap.get(handle) else {
            return false;
        };
        if self.is_array(handle) || self.typed_len(handle).is_some() {
            return false;
        }
        !matches!(
            cell,
            Cell::Collection { .. }
                | Cell::Promise(_)
                | Cell::Symbol { .. }
                | Cell::BigInt(_)
                | Cell::Str(_)
                | Cell::Bytes(_)
        )
    }

    /// Allocates a fresh, unique `Symbol` with the given description.
    pub fn new_symbol(&mut self, description: &str) -> Handle {
        let id = self.next_symbol_id;
        self.next_symbol_id += 1;
        let handle = self.heap.alloc(Cell::Symbol {
            description: alloc::boxed::Box::from(description),
            id,
        });
        self.symbols_by_id.insert(id, handle);
        self.gc_symbol_log.push(id);
        handle
    }

    /// The heap handle of the symbol with the given `id`, if known.
    #[must_use]
    pub fn symbol_for_id(&self, id: u64) -> Option<Handle> {
        self.symbols_by_id.get(&id).copied()
    }

    /// The JavaScript property-key **value** that storage key `key` stores
    /// (the inverse of ToPropertyKey, see [`is_internal_key`]): a Symbol key
    /// (`"\0sym:<id>"`) is its Symbol, any other key a String of its
    /// [`key_text`]. For handing a stored key to code that takes a key value
    /// (the host's member operations, a Proxy trap, a callback).
    pub fn key_value(&mut self, key: &str) -> NanBox {
        if let Some(idstr) = key.strip_prefix(crate::shape::SYMBOL_KEY_PREFIX)
            && let Ok(id) = idstr.parse::<u64>()
            && let Some(sh) = self.symbol_for_id(id)
        {
            return NanBox::handle(sh.to_raw());
        }
        debug_assert!(
            !is_internal_key(key),
            "internal key {} has no JavaScript key value",
            key.escape_debug()
        );
        NanBox::handle(self.key_string(key).to_raw())
    }

    /// A new String holding the JavaScript text of non-internal storage key
    /// `key` ([`key_wtf8`]: lossless, a lone surrogate included).
    pub fn key_string(&mut self, key: &str) -> Handle {
        if is_wtf_key(key) {
            let bytes = key_wtf8(key).into_owned();
            return self.new_string_wtf8(bytes);
        }
        self.new_string(key_text(key))
    }

    /// The storage key ([`user_key_wtf8`], lossless) of the String at `handle`,
    /// or `None` when it is not a string.
    #[must_use]
    pub fn string_key(&self, handle: Handle) -> Option<alloc::string::String> {
        let rope = self.heap.get(handle)?.as_str()?;
        Some(match rope.as_leaf_bytes() {
            Some(b) => user_key_wtf8(b),
            None => user_key_wtf8_owned(rope.materialize_bytes()),
        })
    }

    /// The storage key of String-or-primitive `v`: [`string_key`](Self::string_key)
    /// for a String, else the storage key of its display string (a Symbol is
    /// *not* handled here; callers test for it first).
    #[must_use]
    pub fn display_key(&self, v: NanBox) -> alloc::string::String {
        if let Some(raw) = v.as_handle()
            && let Some(k) = self.string_key(Handle::from_raw(raw))
        {
            return k;
        }
        user_key_owned(self.to_display_string(v))
    }

    /// The `[[Description]]` of the symbol at `handle` as WTF-8 bytes (lossless,
    /// see [`new_symbol_wtf8`](Self::new_symbol_wtf8)): `None` when `handle` is
    /// not a symbol, `Some(None)` for an `undefined` description.
    #[must_use]
    pub fn symbol_description_wtf8(&self, handle: Handle) -> Option<Option<Vec<u8>>> {
        let (d, _) = self.heap.get(handle)?.as_symbol()?;
        Some((d != crate::nbexec::SYMBOL_NO_DESC).then(|| key_wtf8(d).into_owned()))
    }

    /// Allocates a fresh, unique `Symbol` whose description is the String with
    /// WTF-8 bytes `description` (`None`: an `undefined` description). The
    /// description is held in storage-key form ([`user_key_wtf8`]), so a lone
    /// surrogate keeps its identity and no description can spell the reserved
    /// no-description sentinel.
    pub fn new_symbol_wtf8(&mut self, description: Option<&[u8]>) -> Handle {
        match description {
            Some(b) => {
                let d = user_key_wtf8(b);
                self.new_symbol(&d)
            }
            None => self.new_symbol(crate::nbexec::SYMBOL_NO_DESC),
        }
    }

    /// `SymbolDescriptiveString(sym)` (`"Symbol(" + description + ")"`) of the
    /// symbol at `handle` as WTF-8 bytes, or `None` when it is not a symbol.
    #[must_use]
    pub fn symbol_descriptive_wtf8(&self, handle: Handle) -> Option<Vec<u8>> {
        let d = self.symbol_description_wtf8(handle)?.unwrap_or_default();
        let mut out = Vec::with_capacity(d.len() + 8);
        out.extend_from_slice(b"Symbol(");
        out.extend_from_slice(&d);
        out.push(b')');
        Some(out)
    }

    /// SetFunctionName's name for property key `key` (a String, Symbol or other
    /// primitive) with optional `prefix` (`"get"`/`"set"`), as WTF-8 bytes: a
    /// Symbol names `[description]` (empty for an `undefined` description), a
    /// String its own text, lone surrogates included.
    #[must_use]
    pub fn function_name_for_key(&self, key: NanBox, prefix: &str) -> Vec<u8> {
        let mut out = Vec::new();
        if !prefix.is_empty() {
            out.extend_from_slice(prefix.as_bytes());
            out.push(b' ');
        }
        let h = key.as_handle().map(Handle::from_raw);
        if let Some(d) = h.and_then(|h| self.symbol_description_wtf8(h)) {
            if let Some(d) = d {
                out.push(b'[');
                out.extend_from_slice(&d);
                out.push(b']');
            }
        } else if let Some(r) = h.and_then(|h| self.heap.get(h)).and_then(Cell::as_str) {
            r.append_bytes_to(&mut out);
        } else {
            out.extend_from_slice(self.to_display_string(key).as_bytes());
        }
        out
    }

    /// The id of the Symbol at `handle` (as [`symbol_at`](Self::symbol_at)'s,
    /// without copying its description).
    #[must_use]
    pub fn symbol_id(&self, handle: Handle) -> Option<u64> {
        self.heap.get(handle)?.as_symbol().map(|(_, id)| id)
    }

    /// The `(description, id)` of the symbol at `handle`, if it is one.
    #[must_use]
    pub fn symbol_at(&self, handle: Handle) -> Option<(alloc::string::String, u64)> {
        self.heap
            .get(handle)?
            .as_symbol()
            .map(|(d, id)| (alloc::string::String::from(d), id))
    }

    /// Allocates a `BigInt` with value `n`.
    pub fn new_bigint(&mut self, n: crate::bignum::BigInt) -> Handle {
        self.heap.alloc(Cell::BigInt(n))
    }

    /// Allocates a `Proxy` wrapping `target` with trap `handler`.
    pub fn new_proxy(&mut self, target: Handle, handler: Handle) -> Handle {
        self.heap.alloc(Cell::Proxy {
            target,
            handler,
            revoked: false,
        })
    }

    /// The `(target, handler)` of the proxy at `handle`, if it is one.
    #[must_use]
    pub fn proxy_at(&self, handle: Handle) -> Option<(Handle, Handle)> {
        self.heap.get(handle)?.as_proxy()
    }

    /// Whether `GetMethod(handler, name)` is certainly `undefined` without
    /// running code: an ordinary handler chain with no accessor and no
    /// non-nullish data property `name`. `false` means "unknown" (the caller
    /// takes the full lookup).
    pub fn proxy_trap_absent_quiet(&self, handler: Handle, name: &str) -> bool {
        let mut cur = Some(handler);
        for _ in 0..256 {
            let Some(c) = cur else {
                return true;
            };
            let Some(Cell::Object(obj)) = self.heap.get(c) else {
                return false;
            };
            if obj.jit_flags() & crate::object::JIT_FLAG_EXOTIC != 0 || obj.is_prim_wrapper() {
                return false;
            }
            if obj.accessor(name).is_some() {
                return false;
            }
            if let Some(v) = obj.get(name) {
                return v.is_undefined() || v.is_null();
            }
            cur = obj.proto();
        }
        false
    }

    /// The write of OrdinarySetWithOwnDescriptor's final steps
    /// (`Receiver.[[GetOwnProperty]](P)` then a value-only define or
    /// `CreateDataProperty(Receiver, P, V)`) for a **proxy** Receiver, when it
    /// needs no code: every proxy on the way is live with neither a
    /// `getOwnPropertyDescriptor` nor a `defineProperty` trap (so both internal
    /// methods are the target's), and the final ordinary target takes the
    /// write as a plain store. `Some(true)` once written; `None` (nothing
    /// done, nothing observed) for the full protocol.
    pub fn proxy_receiver_define_quiet(
        &mut self,
        receiver: Handle,
        key: &str,
        value: NanBox,
    ) -> Option<bool> {
        let mut r = receiver;
        for _ in 0..64 {
            let Some((target, handler)) = self.proxy_at(r) else {
                return self
                    .create_data_property_plain(r, key, value)
                    .then_some(true);
            };
            if self.proxy_revoked(r)
                || !self.proxy_trap_absent_quiet(handler, "getOwnPropertyDescriptor")
                || !self.proxy_trap_absent_quiet(handler, "defineProperty")
            {
                return None;
            }
            r = target;
        }
        None
    }

    /// Whether the proxy at `handle` has been revoked.
    #[must_use]
    pub fn proxy_revoked(&self, handle: Handle) -> bool {
        self.heap
            .get(handle)
            .and_then(Cell::proxy_revoked)
            .unwrap_or(false)
    }

    /// Revokes the proxy at `handle` (`Proxy.revocable().revoke`).
    pub fn revoke_proxy(&mut self, handle: Handle) {
        if let Some(c) = self.heap.get_mut(handle) {
            c.revoke_proxy();
        }
    }

    /// Rewrites the `target`/`handler` of the proxy at `handle`. Used by snapshot
    /// restore to fill a placeholder proxy once its referents are allocated.
    pub fn proxy_set_targets(&mut self, handle: Handle, target: Handle, handler: Handle) {
        if let Some(Cell::Proxy {
            target: t,
            handler: h,
            ..
        }) = self.heap.get_mut(handle)
        {
            *t = target;
            *h = handler;
        }
    }

    /// The value of the `BigInt` at `handle` (cloned), if it is one.
    #[must_use]
    pub fn bigint_at(&self, handle: Handle) -> Option<crate::bignum::BigInt> {
        self.heap.get(handle)?.as_bigint().cloned()
    }

    /// The own values of up to [`HIDDEN_KEYS_MAX`] keys `keys` (internal
    /// data slots such as a `DataView`'s) of the object at `handle`, each
    /// `None` when absent: what [`get_property`](Self::get_property) reads
    /// for each key of a plain object, without its by-name lookups when the
    /// object's layout is the one `memo` (a caller's own index below
    /// [`HIDDEN_MEMOS`], always used with the same `keys`) last saw — a
    /// layout's keys and their slots never change. `None` for a cell that
    /// is not an object (the caller asks `get_property` instead).
    pub(crate) fn hidden_slots<const N: usize>(
        &mut self,
        handle: Handle,
        keys: &[&str; N],
        memo: usize,
    ) -> Option<[Option<NanBox>; N]> {
        const { assert!(N <= HIDDEN_KEYS_MAX) };
        let o = self.heap.get(handle)?.as_object()?;
        let mut out = [None; N];
        let Some(shape) = o.shaped_shape() else {
            for (v, k) in out.iter_mut().zip(keys) {
                *v = o.get(k);
            }
            return Some(out);
        };
        let slot = &mut self.hidden_memo[memo];
        let slots = match slot {
            Some((s, slots)) if Rc::ptr_eq(s, shape) => slots,
            _ => {
                let mut slots = [None; HIDDEN_KEYS_MAX];
                for (sl, k) in slots.iter_mut().zip(keys) {
                    *sl = shape.lookup(k);
                }
                &mut slot.insert((Rc::clone(shape), slots)).1
            }
        };
        for (v, s) in out.iter_mut().zip(slots.iter()) {
            *v = s.and_then(|s| o.slot(s));
        }
        Some(out)
    }

    /// The value of the `BigInt` at `handle` (borrowed), if it is one.
    #[must_use]
    #[inline]
    pub fn bigint_ref(&self, handle: Handle) -> Option<&crate::bignum::BigInt> {
        self.heap.get(handle)?.as_bigint()
    }

    /// Whether the cell at `handle` is a `BigInt` (no copy of its value).
    #[must_use]
    #[inline]
    pub fn is_bigint(&self, handle: Handle) -> bool {
        self.bigint_ref(handle).is_some()
    }

    /// `a op b` for two BigInt primitives, computed on borrowed values, when
    /// the operator is arithmetic, bitwise, a shift or a comparison and
    /// cannot throw: the very answer [`crate::nbexec::Interp`]'s BigInt
    /// arithmetic gives (that general path clones both values out of the
    /// heap first). `None` for anything else — an operand that is not a
    /// BigInt, a division by zero, `**`, a shift past the size limit or by a
    /// count beyond `i64`, `>>>`, or another operator — which the caller
    /// leaves to the general path (and its errors).
    pub fn bigint_binary_fast(
        &mut self,
        op: crate::ast::BinaryOp,
        a: NanBox,
        b: NanBox,
    ) -> Option<NanBox> {
        self.bigint_binary_try(op, a, b).ok()
    }

    /// [`bigint_binary_fast`](Self::bigint_binary_fast), telling apart why
    /// it declined: `Err(true)` when both operands are BigInts (the general
    /// path then runs no user code), `Err(false)` otherwise.
    pub(crate) fn bigint_binary_try(
        &mut self,
        op: crate::ast::BinaryOp,
        a: NanBox,
        b: NanBox,
    ) -> Result<NanBox, bool> {
        use crate::ast::BinaryOp as B;
        use core::cmp::Ordering;
        let (Some(ha), Some(hb)) = (a.as_handle(), b.as_handle()) else {
            return Err(false);
        };
        let Some(x) = self.bigint_ref(Handle::from_raw(ha)) else {
            return Err(false);
        };
        let Some(y) = self.bigint_ref(Handle::from_raw(hb)) else {
            return Err(false);
        };
        let n = match op {
            // A result past the size limit declines (`Err(true)`): the
            // general path throws the RangeError.
            B::Add => x.try_add(y, self.limits.max_bigint_bits).ok_or(true)?,
            B::Sub => x.try_sub(y, self.limits.max_bigint_bits).ok_or(true)?,
            B::Mul => x.try_mul(y, self.limits.max_bigint_bits).ok_or(true)?,
            B::Div | B::Mod => {
                if y.is_zero() {
                    return Err(true);
                }
                if op == B::Mod {
                    x.rem(y).ok_or(true)?
                } else {
                    x.divmod(y).ok_or(true)?.0
                }
            }
            B::BitAnd => x.bitand(y),
            B::BitOr => x.bitor(y),
            B::BitXor => x.bitxor(y),
            B::Shl | B::Shr => x
                .shift(op == B::Shl, y, self.limits.max_bigint_bits)
                .ok_or(true)?,
            B::Lt => return Ok(NanBox::boolean(x.cmp(y) == Ordering::Less)),
            B::Gt => return Ok(NanBox::boolean(x.cmp(y) == Ordering::Greater)),
            B::LtEq => return Ok(NanBox::boolean(x.cmp(y) != Ordering::Greater)),
            B::GtEq => return Ok(NanBox::boolean(x.cmp(y) != Ordering::Less)),
            B::EqEq | B::EqEqEq => return Ok(NanBox::boolean(x == y)),
            B::NotEq | B::NotEqEq => return Ok(NanBox::boolean(x != y)),
            _ => return Err(true),
        };
        Ok(NanBox::handle(self.new_bigint(n).to_raw()))
    }

    /// Allocates a binding cell ([`Cell::Box`]) holding `undefined`.
    pub fn new_box(&mut self) -> Handle {
        self.heap.alloc(Cell::Box(NanBox::undefined()))
    }

    /// The value of a binding cell: a [`Cell::Box`]'s, or a one-element
    /// array cell's present element 0. `None` for anything else.
    #[must_use]
    pub fn cell_get(&self, handle: Handle) -> Option<NanBox> {
        match self.heap.get(handle)? {
            Cell::Box(v) => Some(*v),
            Cell::Array(a) => a.first().copied().filter(|v| !v.is_hole()),
            _ => None,
        }
    }

    /// The value of the [`Cell::Box`] at `handle`; `None` for anything else.
    #[must_use]
    pub fn box_value(&self, handle: Handle) -> Option<NanBox> {
        match self.heap.get(handle)? {
            Cell::Box(v) => Some(*v),
            _ => None,
        }
    }

    /// Stores `value` in the [`Cell::Box`] at `handle` (with the write
    /// barrier). `false`, changing nothing, for anything else.
    pub fn box_set(&mut self, handle: Handle, value: NanBox) -> bool {
        match self.heap.get_mut(handle) {
            Some(Cell::Box(v)) => *v = value,
            _ => return false,
        }
        self.write_barrier(handle, value);
        true
    }

    /// Allocates an array of `elements` in the heap and returns its handle.
    pub fn new_array(&mut self, elements: Vec<NanBox>) -> Handle {
        self.new_array_cell(elements.into())
    }

    /// [`new_array`](Self::new_array) of a copy of `elements` (kept inline in
    /// the cell when they fit, with no `Vec` made at all).
    pub fn new_array_from_slice(&mut self, elements: &[NanBox]) -> Handle {
        self.new_array_cell(crate::cell::ArrayElems::from_slice(elements))
    }

    /// [`new_array`](Self::new_array) of the values `elements` yields (an
    /// array literal's): a small one is built in place, with no `Vec`.
    pub fn new_array_from_iter(
        &mut self,
        elements: impl ExactSizeIterator<Item = NanBox>,
    ) -> Handle {
        use crate::cell::ARRAY_INLINE_CAP;
        let n = elements.len();
        if n <= ARRAY_INLINE_CAP {
            let mut buf = [NanBox::undefined(); ARRAY_INLINE_CAP];
            for (slot, v) in buf.iter_mut().zip(elements) {
                *slot = v;
            }
            self.new_array_from_slice(&buf[..n])
        } else {
            self.new_array(elements.collect())
        }
    }

    fn new_array_cell(&mut self, elements: crate::cell::ArrayElems) -> Handle {
        let h = self.heap.alloc(Cell::Array(elements));
        // An array created while a `$262.createRealm()` realm is running belongs to
        // *that* realm: record its `%Array.prototype%` explicitly, since the derived
        // default (`object_proto`) is the first realm's. No-op in the single-realm
        // case, which is every program that never calls `$262.createRealm`.
        if let Some(p) = self.array_proto_intrinsic
            && Some(p) != self.root_array_proto
        {
            // (A created realm's own default record: `realm_defaults`.)
            if self.jit_array_proto_default {
                let tag = self.jit_array_tag;
                if let Some(Cell::Array(a)) = self.heap.get_mut(h) {
                    a.set_realm_tag(tag);
                }
                return h;
            }
            self.native_protos.insert(h.to_raw(), p);
            self.gc_side_log.push(h.to_raw());
            self.mark_array_proto_set(h);
        }
        h
    }

    /// The `[[Prototype]]` an array made now by [`new_array`](Self::new_array)
    /// gets: the running realm's `%Array.prototype%`.
    #[must_use]
    pub(crate) fn fresh_array_proto(&self) -> Option<Handle> {
        self.array_proto_intrinsic.or(self.root_array_proto)
    }

    /// The first `%Array.prototype%`: the prototype of every array whose
    /// cell has never had its prototype set
    /// ([`plain_array_root_proto`](Self::plain_array_root_proto)).
    #[must_use]
    pub(crate) fn root_array_proto(&self) -> Option<Handle> {
        self.root_array_proto
    }

    /// Allocates a VM-held host environment cell (see [`Cell::Env`]).
    pub fn new_env(&mut self, env: crate::env::Scope) -> Handle {
        self.heap.alloc(Cell::Env(env))
    }

    /// The host environment held by the [`Cell::Env`] at `handle`, if it is one.
    #[must_use]
    pub fn env_at(&self, handle: Handle) -> Option<crate::env::Scope> {
        self.heap.get(handle)?.as_env().cloned()
    }

    /// Allocates a built-in (native) function with the given id.
    pub fn new_native(&mut self, id: u16) -> Handle {
        self.heap.alloc(Cell::Native(id))
    }

    /// The heap's allocation state now, for
    /// [`functions_since`](Self::functions_since).
    pub(crate) fn alloc_mark(&self) -> crate::heap::AllocMark {
        self.heap.alloc_mark_now()
    }

    /// Appends to `out` the raw handles of the live function cells
    /// allocated since `mark` (what a created realm's build made, for its
    /// `GetFunctionRealm` tags); `false`, having appended nothing, when a
    /// sweep since `mark` no longer tells them apart.
    pub(crate) fn functions_since(&self, mark: crate::heap::AllocMark, out: &mut Vec<u64>) -> bool {
        self.heap.for_each_live_since(mark, |h, c| {
            if matches!(
                c,
                Cell::Native(_)
                    | Cell::HostFn(_)
                    | Cell::BoundNative { .. }
                    | Cell::VmFunction { .. }
            ) {
                out.push(h.to_raw());
            }
        })
    }

    /// Allocates a **host** (dynamically-registered) native function naming the
    /// registry entry `id` (see `Interp::register_fn`, `ROADMAP.md` §4.0).
    pub fn new_host_fn(&mut self, id: u32) -> Handle {
        self.heap.alloc(Cell::HostFn(id))
    }

    /// The host-function registry index at `handle`, or `None` if the cell is
    /// not a host function.
    #[must_use]
    pub fn host_fn_at(&self, handle: Handle) -> Option<u32> {
        self.heap.get(handle)?.as_host_fn()
    }

    /// Records the literal source text of the callable at `handle` (for
    /// `Function.prototype.toString` — see the `fn_source` field).
    pub fn set_fn_source(&mut self, handle: Handle, source: alloc::rc::Rc<str>) {
        self.fn_source.insert(handle.to_raw(), source);
        self.gc_side_log.push(handle.to_raw());
    }

    /// The retained literal source text of the callable at `handle`, if any.
    #[must_use]
    pub fn fn_source(&self, handle: Handle) -> Option<&str> {
        if let Some(s) = self.fn_source.get(&handle.to_raw()) {
            return Some(s);
        }
        // A VM closure's text lives with its function-table entry.
        match self.heap.get(handle) {
            Some(Cell::VmFunction { func, .. }) => self
                .vm_fn_source
                .get(*func as usize)
                .and_then(Option::as_deref),
            _ => None,
        }
    }

    /// Allocates an empty `Map` (`is_set = false`) or `Set` (`is_set = true`),
    /// with room for a few entries: compiled code appends an entry in place
    /// only within the capacity (`jit::coll`), and most collections get some.
    pub fn new_collection(&mut self, is_set: bool) -> Handle {
        self.heap.alloc(Cell::Collection {
            is_set,
            is_weak: false,
            default_proto: 0,
            entries: Vec::with_capacity(4),
            live: 0,
            iters: 0,
            epoch: 0,
            remaps: None,
            index: None,
        })
    }

    /// A hash of `v` consistent with [`same_value_zero`](Self::same_value_zero):
    /// whenever two values are `SameValueZero`-equal they hash the same. The
    /// converse need not hold — [`collection_find`](Self::collection_find)
    /// re-checks every candidate with the real predicate, so a collision only
    /// costs a comparison.
    ///
    /// * numbers — `-0` folds to `+0` and every `NaN` to one canonical bit
    ///   pattern, matching `SameValueZero`;
    /// * strings and BigInts are *value* types across cells, so they hash their
    ///   contents (BigInts by their `Display` form, which is canonical);
    /// * every other reference (object, symbol, …) is identity-compared, so it
    ///   hashes its raw handle.
    fn collection_key_hash(&self, v: NanBox) -> u64 {
        if let Some(n) = v.as_number() {
            return coll_num_hash(n);
        }
        if let Some(raw) = v.as_handle() {
            let cell = self.heap.get_hot(Handle::from_raw(raw));
            if let Some(rope) = cell.and_then(Cell::as_str) {
                return coll_str_hash(rope);
            }
            if let Some(b) = cell.and_then(Cell::as_bigint) {
                return coll_bytes_hash(2, alloc::string::ToString::to_string(b).as_bytes());
            }
            return coll_mix(raw ^ 0x3333_3333_0000_0000);
        }
        // The remaining primitives (bool/null/undefined) discriminate by their
        // own bits, which `strict_equals` compares directly.
        coll_mix(v.to_bits() ^ 0x4444_4444_0000_0000)
    }

    /// [`collection_find_ro`](Self::collection_find_ro) of a collection
    /// with a hash index (`map`, over `entries`) for a String or Number
    /// `key`, its cell read once for both the hash and the compares: the
    /// position found (if any), the key's hash and, on a miss, the index
    /// slot an insert of it takes (`CollIndex::find_free`). `None` for any
    /// other key (the general path's).
    #[inline]
    pub(super) fn coll_probe_lean(
        &self,
        map: &coll_index::CollIndex,
        entries: &[(NanBox, NanBox)],
        key: NanBox,
    ) -> Option<(Option<usize>, u64, usize)> {
        let bits = key.to_bits();
        if let Some(n) = key.as_number() {
            let hash = coll_num_hash(n);
            let (pos, free) = map.find_free(hash, |i| {
                entries.get(i).is_some_and(|(k, _)| {
                    k.to_bits() == bits
                        || k.as_number()
                            .is_some_and(|m| m == n || (m.is_nan() && n.is_nan()))
                })
            });
            return Some((pos, hash, free));
        }
        let Some(Cell::Str(r)) = self.heap.get_hot(Handle::from_raw(key.as_handle()?)) else {
            return None;
        };
        let hash = coll_str_hash(r);
        // (A String equals only a String; a tombstone's hole is no handle.)
        let (pos, free) = map.find_free(hash, |i| {
            entries.get(i).is_some_and(|(k, _)| {
                k.to_bits() == bits
                    || k.as_handle().is_some_and(|h| {
                        matches!(self.heap.get_hot(Handle::from_raw(h)),
                            Some(Cell::Str(e)) if r.same_bytes(e))
                    })
            })
        });
        Some((pos, hash, free))
    }

    /// The index of the entry whose key is `SameValueZero`-equal to `key`, using
    /// (and building on demand) the collection's hash index. `None` if absent or
    /// `handle` is not a collection.
    #[inline]
    fn collection_find(&mut self, handle: Handle, key: NanBox) -> Option<usize> {
        if let Some(found) = self.collection_find_ro(handle, key) {
            return found;
        }
        let hash = self.collection_key_hash(key);
        self.collection_find_hashed(handle, key, hash)
    }

    /// [`collection_find`](Self::collection_find) on one read of the cell,
    /// when that needs no new hash index: an empty collection is answered
    /// at once, one with an index by its probe, and one without an index and
    /// at most [`COLL_SCAN_MAX`] entries (most Maps a program makes stay that
    /// small) by a scan comparing each live key with `key` by
    /// `SameValueZero` (the bits first, then a Number's value, a String's
    /// bytes). `None` when the index must be built first (a larger
    /// collection, or a BigInt key, which compares by value: the index
    /// path's equality).
    fn collection_find_ro(&self, handle: Handle, key: NanBox) -> Option<Option<usize>> {
        let Some(Cell::Collection {
            entries,
            live,
            index,
            ..
        }) = self.heap.get(handle)
        else {
            return Some(None);
        };
        if *live == 0 {
            return Some(None);
        }
        if let Some(map) = index {
            let hash = self.collection_key_hash(key);
            return Some(self.collection_probe(map, entries, key, hash));
        }
        if entries.len() > COLL_SCAN_MAX {
            return None;
        }
        self.collection_scan(entries, key)
    }

    /// [`collection_find_ro`](Self::collection_find_ro)'s scan of the
    /// entries of a collection (with at least one live entry).
    #[inline]
    pub(super) fn collection_scan(
        &self,
        entries: &[(NanBox, NanBox)],
        key: NanBox,
    ) -> Option<Option<usize>> {
        let bits = key.to_bits();
        if let Some(i) = entries.iter().position(|(k, _)| k.to_bits() == bits) {
            // (A tombstone is a hole, which no key is.)
            return Some((!key.is_hole()).then_some(i));
        }
        if let Some(n) = key.as_number() {
            // `SameValueZero` of distinct Number bits: NaN with NaN, `+0`
            // with `-0` (a stored key is never `-0`, the lookup's may be).
            return Some(entries.iter().position(|(k, _)| {
                k.as_number()
                    .is_some_and(|m| m == n || (m.is_nan() && n.is_nan()))
            }));
        }
        let Some(kh) = key.as_handle() else {
            // `undefined`, `null`, a Boolean: equal only to its own bits.
            return Some(None);
        };
        match self.heap.get_hot(Handle::from_raw(kh)) {
            Some(Cell::Str(r)) => {
                for (i, (k, _)) in entries.iter().enumerate() {
                    if let Some(h) = k.as_handle()
                        && let Some(Cell::Str(e)) = self.heap.get_hot(Handle::from_raw(h))
                        && r.same_bytes(e)
                    {
                        return Some(Some(i));
                    }
                }
                Some(None)
            }
            Some(Cell::BigInt(_)) => None,
            // Any other heap value (an object, a Symbol) is equal only to
            // itself: its very bits, which no entry has.
            _ => Some(None),
        }
    }

    /// [`collection_find`](Self::collection_find) with the key's hash already
    /// computed.
    fn collection_find_hashed(&mut self, handle: Handle, key: NanBox, hash: u64) -> Option<usize> {
        if self.collection_index_missing(handle) {
            self.collection_build_index(handle);
        }
        let Some(Cell::Collection {
            index: Some(map),
            entries,
            ..
        }) = self.heap.get(handle)
        else {
            return None;
        };
        self.collection_probe(map, entries, key, hash)
    }

    /// The probe of the index `map` of a collection with `entries` for `key`
    /// (whose hash is `hash`).
    #[inline]
    fn collection_probe(
        &self,
        map: &coll_index::CollIndex,
        entries: &[(NanBox, NanBox)],
        key: NanBox,
        hash: u64,
    ) -> Option<usize> {
        // Fast equality for the common key kinds; anything else (strings,
        // BigInts by value) goes through `SameValueZero`.
        let key_num = key.as_number();
        map.find(hash, |i| {
            entries.get(i).is_some_and(|(k, _)| {
                if k.to_bits() == key.to_bits() {
                    return !k.is_hole();
                }
                match (key_num, k.as_number()) {
                    (Some(a), Some(b)) => a == b || (a.is_nan() && b.is_nan()),
                    (Some(_), None) | (None, Some(_)) => false,
                    (None, None) => !k.is_hole() && self.same_value_zero(*k, key),
                }
            })
        })
    }

    /// Whether the collection at `handle` has no live index (so a lookup must
    /// build one first).
    fn collection_index_missing(&self, handle: Handle) -> bool {
        matches!(
            self.heap.get(handle),
            Some(Cell::Collection { index: None, .. })
        )
    }

    /// Builds the hash index for the collection at `handle` from its entries.
    /// Hashing needs `&self.heap` (a string/BigInt key is read through it), so
    /// the index is assembled first and installed after.
    fn collection_build_index(&mut self, handle: Handle) {
        let Some((_, entries)) = self.heap.get(handle).and_then(Cell::as_collection) else {
            return;
        };
        let mut map = coll_index::CollIndex::with_capacity(entries.len());
        for (i, (k, _)) in entries.iter().enumerate() {
            if k.is_hole() {
                continue; // a tombstone
            }
            map.insert(self.collection_key_hash(*k), i);
        }
        if let Some(Cell::Collection { index, .. }) = self.heap.get_mut(handle) {
            *index = Some(alloc::boxed::Box::new(map));
        }
    }

    /// Drops the index (after a removal, which renumbers the entries after it).
    fn collection_index_clear(&mut self, handle: Handle) {
        if let Some(Cell::Collection { index, .. }) = self.heap.get_mut(handle) {
            *index = None;
        }
    }

    /// Marks a collection as weak (`WeakMap`/`WeakSet`), so its keys are validated.
    pub fn set_collection_weak(&mut self, handle: Handle) {
        if let Some(Cell::Collection { is_weak, .. }) = self.heap.get_mut(handle) {
            *is_weak = true;
            self.note_weak_coll(handle);
        }
    }

    /// Whether `handle` is a weak collection (`WeakMap`/`WeakSet`).
    #[must_use]
    pub fn collection_is_weak(&self, handle: Handle) -> bool {
        matches!(
            self.heap.get(handle),
            Some(Cell::Collection { is_weak: true, .. })
        )
    }

    /// `SameValueZero(a, b)` — the key equality `Map`/`Set` use: strict equality,
    /// except `NaN` equals `NaN` (`+0`/`-0` already compare equal under `===`).
    #[must_use]
    pub fn same_value_zero(&self, a: NanBox, b: NanBox) -> bool {
        self.strict_equals(a, b)
            || (a.as_number().is_some_and(f64::is_nan) && b.as_number().is_some_and(f64::is_nan))
    }

    /// `SameValue(a, b)` — like `===` but `NaN` equals `NaN` and `+0`/`-0` differ.
    /// This is the equality `ValidateAndApplyPropertyDescriptor` uses to decide
    /// whether a non-configurable data property's value actually changed.
    #[must_use]
    pub fn same_value(&self, a: NanBox, b: NanBox) -> bool {
        match (a.as_number(), b.as_number()) {
            (Some(x), Some(y)) => {
                (x == y && (x != 0.0 || x.is_sign_positive() == y.is_sign_positive()))
                    || (x.is_nan() && y.is_nan())
            }
            _ => self.strict_equals(a, b),
        }
    }

    /// Sets `key → value` in the collection at `handle` (inserting or updating,
    /// by `SameValueZero` key match). Returns `false` if not a collection.
    pub fn collection_set(&mut self, handle: Handle, key: NanBox, value: NanBox) -> bool {
        let (is_set, indexed) = match self.heap.get(handle) {
            Some(Cell::Collection { is_set, index, .. }) => (*is_set, index.is_some()),
            _ => return false,
        };
        // `Map.prototype.set` step 5 / `Set.prototype.add` step 4: a `-0` key is
        // normalized to `+0` before it is stored, so the key read back out of
        // `keys()`/`entries()` is `+0`. (A `-0` *value* in a Map is untouched.)
        let key = match key.as_number() {
            Some(n) if n == 0.0 && n.is_sign_negative() => NanBox::number(0.0),
            _ => key,
        };
        let value = if is_set { key } else { value };
        // Look the key up (a small collection without an index by a scan,
        // else through the hash index, built on demand), then write.
        // (An indexed one needs the hash anyway, to index a new entry.)
        let small = if indexed {
            None
        } else {
            self.collection_find_ro(handle, key)
        };
        let hash = if small.is_some() {
            0
        } else {
            self.collection_key_hash(key)
        };
        let pos = match small {
            Some(pos) => pos,
            None => self.collection_find_hashed(handle, key, hash),
        };
        if let Some(i) = pos {
            // `Set.prototype.add` of a key already there changes nothing.
            if is_set {
                return true;
            }
            let Some(Cell::Collection { entries, .. }) = self.get_mut_for_store(handle) else {
                return false;
            };
            entries[i].1 = value;
            self.write_barrier(handle, value);
            return true;
        }
        // A new entry, appended: the write barrier's tail form (so a minor
        // collection rescans only the entries added since the last one) —
        // or none at all for an entry referencing no young object.
        let Some(Cell::Collection {
            entries,
            live,
            index,
            ..
        }) = self.get_mut_appending(handle, key, value)
        else {
            return false;
        };
        let i = entries.len();
        entries.push((key, value));
        *live += 1;
        // (`collection_find_hashed` just built the index if it was missing;
        // a small collection's scan found it had none, and it has none still.)
        if let Some(map) = index {
            map.insert(hash, i);
        }
        // (The generational barrier was the borrow.)
        self.shade_stored(key);
        self.shade_stored(value);
        true
    }

    /// The value for `key` in the collection, or `None` if absent / not a
    /// collection.
    #[must_use]
    pub fn collection_get(&mut self, handle: Handle, key: NanBox) -> Option<NanBox> {
        let i = self.collection_find(handle, key)?;
        let (_, entries) = self.heap.get(handle)?.as_collection()?;
        entries.get(i).map(|(_, v)| *v)
    }

    /// Whether the collection contains `key`.
    pub fn collection_has(&mut self, handle: Handle, key: NanBox) -> bool {
        self.collection_find(handle, key).is_some()
    }

    /// Removes `key`; returns whether it was present.
    /// `Map.clear()` / `Set.clear()` — removes all entries.
    pub fn collection_clear(&mut self, handle: Handle) {
        if let Some(Cell::Collection {
            entries,
            live,
            iters,
            ..
        }) = self.heap.get_mut(handle)
        {
            if *iters == 0 {
                entries.clear();
            } else {
                // An attached iterator keeps its cursor: every entry becomes a
                // tombstone, and entries added later are appended after them.
                for e in entries.iter_mut() {
                    *e = (NanBox::hole(), NanBox::hole());
                }
            }
            *live = 0;
        }
        self.collection_index_clear(handle);
    }

    /// `Map.delete(key)` / `Set.delete(value)` — removes the entry, returning
    /// whether one was present.
    pub fn collection_delete(&mut self, handle: Handle, key: NanBox) -> bool {
        let hash = self.collection_key_hash(key);
        let Some(i) = self.collection_find_hashed(handle, key, hash) else {
            return false;
        };
        let Some(Cell::Collection {
            entries,
            live,
            index,
            ..
        }) = self.get_mut_for_store(handle)
        else {
            return false;
        };
        // (No reference is stored: the precise barrier has nothing to do.)
        // A tombstone in place: no renumbering, so live iterators' cursors and
        // the hash index stay valid (the index just drops this one position).
        entries[i] = (NanBox::hole(), NanBox::hole());
        *live -= 1;
        if let Some(map) = index {
            map.remove(hash, i);
            // The oldest entry went: step the dead-prefix mark over it (and
            // any tombstones right behind it, each passed over once).
            if i == map.head as usize {
                map.head = dead_prefix_end(entries, i);
            }
        }
        self.collection_maybe_compact(handle);
        true
    }

    /// Drops the tombstones once they dominate: when no live iterator is
    /// attached (so no cursor is renumbered), or — iterators attached but
    /// abandoned, say — once they outnumber live entries four to one. The
    /// renumbering is kept for iterators one epoch behind.
    fn collection_maybe_compact(&mut self, handle: Handle) {
        let Some(Cell::Collection {
            entries,
            live,
            iters,
            epoch,
            remaps,
            index,
            ..
        }) = self.heap.get_mut(handle)
        else {
            return;
        };
        let dead = entries.len() - *live as usize;
        let due = if *iters == 0 {
            dead > 16 && dead > *live as usize
        } else {
            dead > 4 * (*live as usize) + 1024
        };
        if !due {
            return;
        }
        let mut map = Vec::with_capacity(entries.len() + 1);
        let mut next = 0u32;
        for e in entries.iter() {
            map.push(next);
            if !e.0.is_hole() {
                next += 1;
            }
        }
        map.push(next);
        entries.retain(|e| !e.0.is_hole());
        if *iters > 0 {
            let remaps = remaps.get_or_insert_with(Default::default);
            if remaps.len() == 8 {
                remaps.remove(0);
            }
            remaps.push((*epoch, map));
        } else {
            *remaps = None;
        }
        *epoch = epoch.wrapping_add(1);
        *index = None;
    }

    /// Attaches a live iterator to the collection at `handle`; returns the
    /// collection's current epoch (the iterator's cursor is in its numbering).
    pub fn collection_iter_attach(&mut self, handle: Handle) -> u32 {
        // (A count changes, no reference: the precise barrier has nothing
        // to record.)
        match self.get_mut_for_store(handle) {
            Some(Cell::Collection { iters, epoch, .. }) => {
                *iters += 1;
                *epoch
            }
            _ => 0,
        }
    }

    /// Attaches a live iterator (`kind`: 0 keys, 1 values, 2 entries) to the
    /// collection at `coll` and returns its cursor state, an internal array
    /// `[kind, cursor, epoch, last key, status]` stepped by
    /// [`collection_iter_advance`](Self::collection_iter_advance). The cursor is
    /// the raw position of the next entry to consider; `epoch` the collection
    /// numbering it belongs to; `last` the last-yielded key (meaningful once
    /// `status` is 1 = started; 2 = exhausted and detached).
    pub fn collection_iter_state(&mut self, coll: Handle, kind: u8) -> Handle {
        let epoch = self.collection_iter_attach(coll);
        self.new_array(alloc::vec![
            NanBox::number(f64::from(kind)),
            NanBox::number(0.0),
            NanBox::number(f64::from(epoch)),
            NanBox::undefined(),
            NanBox::number(0.0),
        ])
    }

    /// Records the learned layout of a live Set/Map iterator
    /// (`coll_iter_layout`), and its shape word and slots for compiled code.
    pub(crate) fn set_coll_iter_layout(&mut self, l: Option<hidden_layout::HiddenLayout<2>>) {
        #[cfg(all(feature = "jit", jit_native))]
        if let Some(l) = &l {
            self.coll_iter_shape = crate::jit::shape_word(l.shape());
            self.coll_iter_slots = l.slots();
        }
        self.coll_iter_layout = l;
    }

    /// One step of the live iterator whose state (see
    /// [`collection_iter_state`](Self::collection_iter_state)) is `state` over
    /// the collection `coll`: `(kind, key, value)` of the next live entry, or
    /// `None` once exhausted (detaching it; it then stays done whatever later
    /// mutations happen).
    pub fn collection_iter_advance(
        &mut self,
        state: Handle,
        coll: Handle,
    ) -> Option<(u8, NanBox, NanBox)> {
        if coll_step_lean_enabled() {
            return self
                .collection_iter_advance_kv(state, coll)
                .map(|(kind, k, v, _)| (kind, k, v));
        }
        self.collection_iter_advance_plain(state, coll)
    }

    /// [`collection_iter_advance`](Self::collection_iter_advance), with
    /// whether the collection is a `Set` as well. The common step — the
    /// state's numbers exactly the ones it writes (`kind` 0, 1 or 2, a
    /// `status` of 0 or 1, the collection's own epoch: no compaction since)
    /// — is one pass over the state and the collection, which tests those
    /// by their bits, rewrites only the cursor, the last key and the
    /// status, and runs the write barrier only for a heap key; any other
    /// state takes the general step.
    pub fn collection_iter_advance_kv(
        &mut self,
        state: Handle,
        coll: Handle,
    ) -> Option<(u8, NanBox, NanBox, bool)> {
        // (A Number's bits are its `f64`'s.)
        const ZERO: u64 = 0.0f64.to_bits();
        const ONE: u64 = 1.0f64.to_bits();
        const TWO: u64 = 2.0f64.to_bits();
        let quick = match self.heap.get(state).and_then(Cell::as_array) {
            Some(&[kind, idx, epoch, _, status]) => {
                let kind = match kind.to_bits() {
                    ZERO => Some(0u8),
                    ONE => Some(1),
                    TWO => Some(2),
                    _ => None,
                };
                let ok = matches!(status.to_bits(), ZERO | ONE);
                match (kind, idx.as_number()) {
                    (Some(kind), Some(i)) if ok && (0.0..4_294_967_295.0).contains(&i) => {
                        Some((kind, i as u32 as usize, epoch.to_bits()))
                    }
                    _ => None,
                }
            }
            _ => None,
        };
        let Some((kind, idx, epoch_bits)) = quick else {
            let is_set = self.collection_is_set(coll).unwrap_or(false);
            return self
                .collection_iter_advance_plain(state, coll)
                .map(|(kind, k, v)| (kind, k, v, is_set));
        };
        let (next, is_set) = match self.heap.get_mut(coll) {
            Some(Cell::Collection {
                epoch,
                entries,
                index,
                is_set,
                ..
            }) if NanBox::number(f64::from(*epoch)).to_bits() == epoch_bits => {
                // (As the general step: no live entry lies before the dead
                // prefix's end; a scan from there extends it.)
                let head = index.as_deref_mut().map_or(0, |m| m.head as usize);
                let from = idx.max(head);
                let found = entries
                    .get(from..)
                    .and_then(|rest| rest.iter().position(|e| !e.0.is_hole()))
                    .map(|i| from + i);
                if from == head
                    && let Some(m) = index.as_deref_mut()
                {
                    m.head = u32::try_from(found.unwrap_or(entries.len())).unwrap_or(0);
                }
                (found.map(|i| (i, entries[i].0, entries[i].1)), *is_set)
            }
            _ => {
                let is_set = self.collection_is_set(coll).unwrap_or(false);
                return self
                    .collection_iter_advance_plain(state, coll)
                    .map(|(kind, k, v)| (kind, k, v, is_set));
            }
        };
        let a = self.heap.get_mut(state)?.as_array_mut()?.as_mut_slice();
        if a.len() < 5 {
            return None;
        }
        let Some((pos, k, v)) = next else {
            a[4] = NanBox::number(2.0);
            self.collection_iter_detach(coll);
            return None;
        };
        a[1] = NanBox::number(f64::from(u32::try_from(pos + 1).unwrap_or(u32::MAX)));
        a[3] = k;
        a[4] = NanBox::number(1.0);
        if k.as_handle().is_some() {
            self.write_barrier(state, k);
        }
        Some((kind, k, v, is_set))
    }

    /// [`collection_iter_advance`](Self::collection_iter_advance)'s general
    /// form (`KATAAN_JIT_COLLSTEP=0`).
    fn collection_iter_advance_plain(
        &mut self,
        state: Handle,
        coll: Handle,
    ) -> Option<(u8, NanBox, NanBox)> {
        let num = |v: NanBox| v.as_number().unwrap_or(0.0);
        let (kind, idx, epoch, last) = match self.heap.get(state)?.as_array()? {
            [kind, idx, epoch, last, status] => {
                let status = num(*status);
                if status >= 2.0 {
                    return None;
                }
                (
                    num(*kind) as u8,
                    num(*idx) as usize,
                    num(*epoch) as u32,
                    (status >= 1.0).then_some(*last),
                )
            }
            _ => return None,
        };
        // Entries are deleted in place (tombstones), so the cursor only needs
        // rebasing after a compaction renumbered them: with none since it was
        // saved (the common case), the next live entry is read in one look.
        // (Only the dead-prefix mark changes: no reference is stored.)
        let (next, now) = match self.get_mut_for_store(coll) {
            Some(Cell::Collection {
                epoch: e,
                entries,
                index,
                ..
            }) if *e == epoch => {
                // No live entry lies before the dead prefix's end; a scan from
                // there extends it to the entry found.
                let head = index.as_deref_mut().map_or(0, |m| m.head as usize);
                let from = idx.max(head);
                let found = entries
                    .get(from..)
                    .and_then(|rest| rest.iter().position(|e| !e.0.is_hole()))
                    .map(|i| from + i);
                if from == head
                    && let Some(m) = index.as_deref_mut()
                {
                    m.head = u32::try_from(found.unwrap_or(entries.len())).unwrap_or(0);
                }
                (found.map(|i| (i, entries[i].0, entries[i].1)), epoch)
            }
            _ => {
                let (idx, now) = self.collection_iter_rebase(coll, idx, epoch, last);
                (self.collection_next_live(coll, idx), now)
            }
        };
        // (`k`, the one reference stored, takes the precise barrier below.)
        let a = self.get_mut_for_store(state)?.as_array_mut()?;
        let Some((pos, k, v)) = next else {
            a[4] = NanBox::number(2.0);
            self.collection_iter_detach(coll);
            return None;
        };
        a[1] = NanBox::number((pos + 1) as f64);
        a[2] = NanBox::number(f64::from(now));
        a[3] = k;
        a[4] = NanBox::number(1.0);
        self.write_barrier(state, k);
        Some((kind, k, v))
    }

    /// Detaches an exhausted live iterator (see [`Realm::collection_iter_attach`]).
    pub fn collection_iter_detach(&mut self, handle: Handle) {
        if let Some(Cell::Collection { iters, .. }) = self.get_mut_for_store(handle) {
            *iters = iters.saturating_sub(1);
        }
    }

    /// Brings a live iterator's cursor `idx` from epoch `from` to the
    /// collection's current numbering: exact across one compaction; across
    /// more, past the last-yielded key `last` when it is still present, else
    /// clamped. Returns `(cursor, current epoch)`.
    pub fn collection_iter_rebase(
        &mut self,
        handle: Handle,
        idx: usize,
        from: u32,
        last: Option<NanBox>,
    ) -> (usize, u32) {
        let (now, exact) = match self.heap.get(handle) {
            Some(Cell::Collection {
                epoch,
                remaps,
                entries,
                ..
            }) => {
                if *epoch == from {
                    return (idx, from);
                }
                // Carry the cursor through each recorded compaction since `from`.
                let remaps = remaps.as_deref().map_or(&[][..], |r| &r[..]);
                let exact = remaps.iter().position(|(e, _)| *e == from).map(|start| {
                    remaps[start..]
                        .iter()
                        .fold(idx, |i, (_, m)| m[i.min(m.len() - 1)] as usize)
                });
                (*epoch, exact.map(|i| i.min(entries.len())))
            }
            _ => return (idx, from),
        };
        if let Some(i) = exact {
            return (i, now);
        }
        let len = self.collection_raw_len(handle);
        let i = last
            .and_then(|k| self.collection_find(handle, k))
            .map_or(idx.min(len), |q| q + 1);
        (i, now)
    }

    /// The length of the raw entry list (live entries plus tombstones).
    fn collection_raw_len(&self, handle: Handle) -> usize {
        match self.heap.get(handle) {
            Some(Cell::Collection { entries, .. }) => entries.len(),
            _ => 0,
        }
    }

    /// The first live entry at raw position `from` or later, as
    /// `(position, key, value)`; `None` once the end is reached.
    #[must_use]
    pub fn collection_next_live(
        &self,
        handle: Handle,
        from: usize,
    ) -> Option<(usize, NanBox, NanBox)> {
        let Some(Cell::Collection { entries, index, .. }) = self.heap.get(handle) else {
            return None;
        };
        let head = index.as_deref().map_or(0, |m| m.head as usize);
        entries
            .iter()
            .enumerate()
            .skip(from.max(head))
            .find(|(_, e)| !e.0.is_hole())
            .map(|(i, &(k, v))| (i, k, v))
    }

    /// The number of entries, or `None` if not a collection.
    #[must_use]
    pub fn collection_size(&self, handle: Handle) -> Option<usize> {
        match self.heap.get(handle)? {
            Cell::Collection { live, .. } => Some(*live as usize),
            _ => None,
        }
    }

    /// A snapshot of the collection's entries (for iteration / `forEach`).
    #[must_use]
    pub fn collection_entries(&self, handle: Handle) -> Option<Vec<(NanBox, NanBox)>> {
        let (_, entries) = self.heap.get(handle)?.as_collection()?;
        Some(entries.iter().copied().filter(|e| !e.0.is_hole()).collect())
    }

    /// Whether the collection at `handle` is a `Set` (vs a `Map`).
    #[must_use]
    pub fn collection_is_set(&self, handle: Handle) -> Option<bool> {
        Some(self.heap.get(handle)?.as_collection()?.0)
    }

    /// The native-function id at `handle`, or `None` if it is not a native.
    #[must_use]
    pub fn native_at(&self, handle: Handle) -> Option<u16> {
        self.heap.get(handle)?.as_native()
    }

    /// The `(id, target)` of a bound native at `handle`.
    #[must_use]
    pub fn bound_native_at(&self, handle: Handle) -> Option<(u16, Handle)> {
        self.heap.get(handle)?.as_bound_native()
    }

    /// The `(id, entry)` of a bound native at `handle`: its family id and
    /// its method's entry code there (`crate::nbexec::native_entry`; `0`
    /// for none), read with no look at its target.
    #[must_use]
    #[inline]
    pub(crate) fn bound_entry_at(&self, handle: Handle) -> Option<(u16, u16)> {
        self.heap.get(handle)?.as_bound_entry()
    }

    /// The `(id, target, entry)` of a bound native at `handle` (see
    /// [`bound_entry_at`](Self::bound_entry_at)).
    #[must_use]
    #[inline]
    pub(crate) fn bound_native_parts(&self, handle: Handle) -> Option<(u16, Handle, u16)> {
        match self.heap.get(handle)? {
            Cell::BoundNative { id, target, entry } => Some((*id, *target, *entry)),
            _ => None,
        }
    }

    /// The entry code of a bound native `id` bound to `target`
    /// (`crate::nbexec::native_entry::entry_of`).
    #[inline]
    pub(crate) fn bound_entry_of(&self, id: u16, target: Handle) -> u16 {
        crate::nbexec::native_entry::entry_of(id, || self.string_leaf_bytes(target))
    }

    /// Allocates a bound native function (e.g. a promise resolve/reject).
    pub fn new_bound_native(&mut self, id: u16, target: Handle) -> Handle {
        let entry = self.bound_entry_of(id, target);
        self.heap.alloc(Cell::BoundNative { id, target, entry })
    }

    /// [`new_bound_native`](Self::new_bound_native) of a family method whose
    /// entry code the caller knows (`native_entry::table_entry_base`): one
    /// that names the target string's method.
    pub(crate) fn new_bound_native_entry(&mut self, id: u16, target: Handle, entry: u16) -> Handle {
        debug_assert_eq!(
            crate::nbexec::native_entry::entry_name(id, entry).map(str::as_bytes),
            self.string_leaf_bytes(target)
        );
        self.heap.alloc(Cell::BoundNative { id, target, entry })
    }

    /// Allocates a `Date` from a millisecond timestamp.
    pub fn new_date(&mut self, ms: f64) -> Handle {
        self.heap.alloc(Cell::Date(ms))
    }

    /// Allocates a branded `Temporal.*` instance. The instance is an **ordinary
    /// extensible object** so all property machinery (get/set/defineProperty/
    /// isExtensible/…) applies to it; the immutable Temporal record is stashed in
    /// a hidden `TEMPORAL_SLOT` internal slot as a non-enumerable data carrier
    /// ([`Cell::TemporalData`]) that is never surfaced as a value.
    pub fn new_temporal(&mut self, data: crate::temporal_iso::TemporalData) -> Handle {
        let obj = self.new_object();
        let carrier = self
            .heap
            .alloc(Cell::TemporalData(alloc::rc::Rc::new(data)));
        self.set_hidden_property(obj, TEMPORAL_SLOT, NanBox::handle(carrier.to_raw()));
        obj
    }

    /// The `Temporal.*` internal-slot record, if `handle` is a Temporal instance
    /// (i.e. an ordinary object carrying the hidden `TEMPORAL_SLOT` data cell).
    #[must_use]
    pub fn temporal_at(
        &self,
        handle: Handle,
    ) -> Option<alloc::rc::Rc<crate::temporal_iso::TemporalData>> {
        let carrier = self.get_property(handle, TEMPORAL_SLOT)?.as_handle()?;
        self.heap
            .get(Handle::from_raw(carrier))
            .and_then(Cell::as_temporal)
            .cloned()
    }

    /// The timestamp (ms) of the `Date` at `handle`, if it is one.
    #[must_use]
    pub fn date_at(&self, handle: Handle) -> Option<f64> {
        self.heap.get(handle)?.as_date()
    }

    /// Sets a `Date`'s timestamp (for the `set*` mutators). Returns whether the
    /// handle was a Date.
    pub fn set_date_ms(&mut self, handle: Handle, ms: f64) -> bool {
        if let Some(cell @ Cell::Date(_)) = self.heap.get_mut(handle) {
            *cell = Cell::Date(ms);
            true
        } else {
            false
        }
    }

    /// Allocates a `RegExp` from its WTF-8 source bytes and flags.
    pub fn new_regexp(&mut self, source: &[u8], flags: &str) -> Handle {
        // A regex literal evaluated in a loop makes a RegExp per evaluation
        // from the same source and flags: share the last one's (and the
        // program it compiled to) rather than copying and looking them up.
        // A few pairs, so literals evaluated in turn (two regexes applied to
        // each line) do not evict each other.
        let hit = self
            .regexp_literal_memo
            .iter()
            .flatten()
            .find_map(|(s, f, p)| {
                (**s == *source && **f == *flags)
                    .then(|| (s.clone(), f.clone(), builtins_fast::memo_program(p)))
            });
        #[cfg_attr(not(feature = "regex"), allow(unused_variables))]
        let (source, flags, program) = match hit {
            Some(hit) => hit,
            None => {
                let s: alloc::rc::Rc<[u8]> = alloc::rc::Rc::from(source);
                let f: alloc::rc::Rc<str> = alloc::rc::Rc::from(flags);
                let i = self.regexp_literal_next;
                self.regexp_literal_next = (i + 1) % REGEXP_LITERAL_MEMOS;
                self.regexp_literal_memo[i] = Some((s.clone(), f.clone(), Default::default()));
                (s, f, Default::default())
            }
        };
        self.heap.alloc(Cell::RegExp {
            source,
            flags,
            last_index: 0,
            #[cfg(feature = "regex")]
            compiled: core::cell::RefCell::new(program),
        })
    }

    /// A regex literal's RegExp made without the host: what the host's
    /// `new_regexp` makes once [`regexp_literal_plain`](Realm::regexp_literal_plain)
    /// holds in a single-realm run (`KATAAN_REGEXP_LIT=0` never does). `None`
    /// otherwise.
    ///
    /// With `lend` (the literal is the first argument of the call right
    /// after it, which alone reads it: `nbvm::Op::NewRegExp`), a RegExp of
    /// that source and flags in the lending pool (see
    /// [`regexp_lend_return`](Realm::regexp_lend_return)) is taken instead,
    /// its `lastIndex` reset: an object no program can reach is
    /// indistinguishable from a new one.
    pub(crate) fn new_regexp_literal(
        &mut self,
        source: &[u8],
        flags: &str,
        lend: bool,
    ) -> Option<Handle> {
        if self.in_created_realm {
            // A created realm's: tagged with its own `%RegExp.prototype%`,
            // as the host's `new_regexp` links it there.
            self.running_regexp_default().filter(|_| regexp_lit_on())?;
            let h = self.new_regexp(source, flags);
            self.note_created_fn(h.to_raw(), self.running_realm as usize - 1);
            return Some(h);
        }
        if !(self.regexp_literal_plain && regexp_lit_on()) {
            return None;
        }
        if lend && let Some(h) = self.regexp_lend_take(source, flags) {
            return Some(h);
        }
        Some(self.new_regexp(source, flags))
    }

    /// A RegExp of `source` and `flags` from the lending pool, `lastIndex`
    /// 0, or `None`.
    fn regexp_lend_take(&mut self, source: &[u8], flags: &str) -> Option<Handle> {
        // (Compared by reading the cell; only a taken cell whose `lastIndex`
        // a call moved is written, through the barrier.)
        let mut found = None;
        for (i, slot) in self.regexp_lend_pool.iter().enumerate() {
            let Some(h) = *slot else {
                continue;
            };
            if let Some(Cell::RegExp {
                source: s,
                flags: f,
                last_index,
                ..
            }) = self.heap.get(h)
                && short_bytes_eq(s, source)
                && short_bytes_eq(f.as_bytes(), flags.as_bytes())
            {
                found = Some((i, h, *last_index != 0));
                break;
            }
        }
        let (i, h, moved) = found?;
        if moved && let Some(Cell::RegExp { last_index, .. }) = self.heap.get_mut(h) {
            *last_index = 0;
        }
        self.regexp_lend_pool[i] = None;
        Some(h)
    }

    /// Hands the RegExp `re` back to the lending pool: a lending literal's
    /// object (`nbvm::Op::NewRegExp`'s `lend`) after the one call that read
    /// it ran as the one-step algorithm over a pristine RegExp, which hands
    /// the object to no code and leaves it owning no property — so nothing
    /// holds it but that call's dead argument register. (Taking it again
    /// resets its `lastIndex`.) A full pool keeps what it has.
    #[cfg_attr(not(all(feature = "jit", jit_native)), allow(dead_code))]
    pub(crate) fn regexp_lend_return(&mut self, re: NanBox) {
        let Some(raw) = re.as_handle() else {
            return;
        };
        let h = Handle::from_raw(raw);
        // (Not while an interleaved collection marks: a pooled cell taken
        // again would be a reachable object its marker never saw.)
        // (Only the main realm's literals lend: a created realm's RegExp
        // reports its own realm's prototype.)
        if !matches!(self.heap.get(h), Some(Cell::RegExp { .. }))
            || self.is_created_fn(h)
            || self.incremental.is_some()
            || self.aux_props.contains_key(&raw)
            || self.regexp_lend_pool.contains(&Some(h))
        {
            return;
        }
        if let Some(slot) = self.regexp_lend_pool.iter_mut().find(|s| s.is_none()) {
            *slot = Some(h);
        }
    }

    /// Empties the lending pool (before a collection or a cell swap).
    fn regexp_lend_clear(&mut self) {
        self.regexp_lend_pool = [None; REGEXP_LEND_POOL];
    }

    /// Records that the host linked a regex literal to `proto` (see
    /// [`regexp_literal_plain`](Realm::regexp_literal_plain)).
    pub(crate) fn note_regexp_literal(&mut self, proto: Handle) {
        // (A created realm's literals are its own records': the main
        // realm's flag stays as its own literals left it.)
        if !self.in_created_realm {
            self.regexp_literal_plain = self.regexp_default_proto == Some(proto);
        }
    }

    /// Recompiles the `RegExp` at `handle` in place (`RegExp.prototype.compile`):
    /// replaces its source/flags, drops the cached compiled program, and resets
    /// `lastIndex` to 0. A no-op if `handle` is not a RegExp.
    pub fn recompile_regexp(&mut self, handle: Handle, source: &[u8], flags: &str) {
        if let Some(Cell::RegExp {
            source: s,
            flags: f,
            last_index,
            #[cfg(feature = "regex")]
            compiled,
        }) = self.heap.get_mut(handle)
        {
            *s = alloc::rc::Rc::from(source);
            *f = alloc::rc::Rc::from(flags);
            *last_index = 0;
            #[cfg(feature = "regex")]
            {
                *compiled.borrow_mut() = None;
            }
        }
    }

    /// The compiled program for the `RegExp` at `handle`, compiled+cached on first
    /// use (RE-P1) and returned as a cheap `Rc` clone thereafter. Returns `None`
    /// if `handle` is not a `RegExp` or its pattern fails to compile (callers then
    /// surface the same `null`/error behavior as a fresh `Regex::new` failure).
    ///
    /// The cache is a transient `RefCell` on the cell; it holds no heap handles
    /// and is never serialized, so reusing one RegExp across many calls compiles
    /// the pattern exactly once. `lastIndex` is independent mutable state and is
    /// not touched here.
    #[cfg(feature = "regex")]
    #[must_use]
    pub fn regex_compiled(&self, handle: Handle) -> Option<alloc::rc::Rc<crate::regex::Regex>> {
        let Some(Cell::RegExp {
            source,
            flags,
            compiled,
            ..
        }) = self.heap.get(handle)
        else {
            return None;
        };
        if let Some(rc) = compiled.borrow().as_ref() {
            return Some(rc.clone());
        }
        if let Some(re) = self.regex_program_lookup(source, flags) {
            *compiled.borrow_mut() = Some(re.clone());
            self.regexp_literal_memo_note(source, &re);
            return Some(re);
        }
        // The regex engine parses `&str`; a lone surrogate in the pattern has no
        // `char` form, so it is rewritten to the equivalent `\u` escape (see
        // `regex::pattern_from_wtf8`). `source` is served from the exact bytes above.
        let re = alloc::rc::Rc::new(
            crate::regex::Regex::new(&crate::regex::pattern_from_wtf8(source, flags), flags)
                .ok()?,
        );
        *compiled.borrow_mut() = Some(re.clone());
        self.regex_program_remember(source, flags, &re);
        self.regexp_literal_memo_note(source, &re);
        Some(re)
    }

    /// The `RegExp`'s `lastIndex` (0 if not a RegExp).
    #[must_use]
    pub fn regex_last_index(&self, handle: Handle) -> usize {
        match self.heap.get(handle) {
            Some(Cell::RegExp { last_index, .. }) => *last_index,
            _ => 0,
        }
    }

    /// Sets the `RegExp`'s `lastIndex`.
    pub fn set_regex_last_index(&mut self, handle: Handle, n: usize) {
        if let Some(Cell::RegExp { last_index, .. }) = self.heap.get_mut(handle) {
            *last_index = n;
        }
    }

    /// Whether a `RegExp`'s `lastIndex` has been *materialized* as an explicit
    /// auxiliary own property — via `defineProperty` or a non-canonical assignment
    /// (an object/`NaN`/negative/non-integer value) — as opposed to the synthesized
    /// data property every RegExp carries in its compact cell field. The stateful
    /// `lastIndex` write paths use this to decide whether to mirror the value into
    /// the aux slot and to honor a user-installed `writable: false`.
    #[must_use]
    pub fn regex_aux_last_index_defined(&self, handle: Handle) -> bool {
        if !self.aux_props.contains_key(&handle.to_raw()) {
            return false;
        }
        self.aux_obj(handle)
            .is_some_and(|o| o.contains("lastIndex") || o.accessor("lastIndex").is_some())
    }

    /// Whether the cell at `handle` is a RegExp with no auxiliary object:
    /// then its `lastIndex` is the own writable data property RegExpAlloc
    /// made, held in the cell's slot, and the RegExp is extensible and not
    /// frozen (a descriptor of its own, a non-extensible or frozen mark all
    /// live in that object). Reading `lastIndex` is the slot; writing a
    /// canonical index is storing it.
    #[must_use]
    #[inline]
    pub fn regexp_lean_last_index(&self, handle: Handle) -> bool {
        matches!(self.heap.get(handle), Some(Cell::RegExp { .. }))
            && !self.aux_props.contains_key(&handle.to_raw())
    }

    /// The named own data property `key` (not an index, not `length`) of
    /// the Array at `handle`, read from its auxiliary object through `cache`
    /// (a match result's `index` / `input` / `groups`): `None` when the cell
    /// is no Array, has no auxiliary object, or that object has no such data
    /// slot (an accessor, an absent key).
    #[must_use]
    #[inline]
    pub fn array_named_cached_get(
        &self,
        handle: Handle,
        key: &str,
        cache: &mut crate::ic::PropertyCache,
    ) -> Option<NanBox> {
        if !matches!(self.heap.get(handle), Some(Cell::Array(_))) {
            return None;
        }
        let aux = match self.aux_link_of(handle) {
            Some(aux) => aux,
            None => *self.aux_props.get(&handle.to_raw())?,
        };
        self.heap.get(aux)?.as_object()?.cached_get(key, cache)
    }

    /// After a hit of [`array_named_data`](Self::array_named_data) on the
    /// array at `handle`: its `aux_links` entry, made again if a collection
    /// or another array emptied it (so compiled code's next read of it
    /// finds it there).
    #[inline]
    #[cfg_attr(not(all(feature = "jit", jit_native)), allow(dead_code))]
    pub(crate) fn relink_aux(&mut self, handle: Handle) {
        if self.aux_link_of(handle).is_none()
            && let Some(&aux) = self.aux_props.get(&handle.to_raw())
        {
            self.note_aux_link(handle, aux);
        }
    }

    /// [`array_named_cached_get`](Self::array_named_cached_get) behind the
    /// checks `nbvm::vm_get_prop` makes before it reaches it for an Array:
    /// not host-exotic, and `key` neither `length` nor index-like (the
    /// element store's). So a hit is that read's answer — what compiled
    /// code's property helpers take first, before their general path.
    #[must_use]
    #[inline]
    pub fn array_named_data(
        &self,
        handle: Handle,
        key: &str,
        cache: &mut crate::ic::PropertyCache,
    ) -> Option<NanBox> {
        // (The cell kind first: every other kind of receiver a property
        // helper meets leaves at once.)
        if !matches!(self.heap.get(handle), Some(Cell::Array(_)))
            || !array_named_key(key)
            || self.is_host_exotic(handle)
        {
            return None;
        }
        let aux = match self.aux_link_of(handle) {
            Some(aux) => aux,
            None => *self.aux_props.get(&handle.to_raw())?,
        };
        self.heap.get(aux)?.as_object()?.cached_get(key, cache)
    }

    /// The `(source, flags)` of the `RegExp` at `handle` (owned), if it is one.
    ///
    /// The source is rendered lossily (a lone surrogate → U+FFFD) because it
    /// feeds `&str`-typed consumers — the regex engine, `toString`-style display,
    /// and the many `is_some()` brand checks. The observable
    /// `RegExp.prototype.source` reads [`Realm::regexp_source_bytes`] instead,
    /// which round-trips exactly.
    #[must_use]
    pub fn regexp_at(
        &self,
        handle: Handle,
    ) -> Option<(alloc::string::String, alloc::string::String)> {
        let (s, f) = self.heap.get(handle)?.as_regexp()?;
        Some((
            crate::wtf8::to_string_lossy(s),
            alloc::string::String::from(f),
        ))
    }

    /// The `RegExp` at `handle`'s pattern source as **WTF-8 bytes** — lossless,
    /// so `eval("/" + String.fromCharCode(0xD800) + "/").source` reproduces the
    /// lone surrogate the program text held.
    #[must_use]
    pub fn regexp_source_bytes(&self, handle: Handle) -> Option<alloc::vec::Vec<u8>> {
        Some(self.heap.get(handle)?.as_regexp()?.0.to_vec())
    }

    /// Allocates a pending `Promise`.
    pub fn new_promise(&mut self) -> Handle {
        self.heap.alloc(Cell::Promise(crate::cell::PromiseState {
            status: crate::cell::PromiseStatus::Pending,
            value: NanBox::undefined(),
            reactions: alloc::vec::Vec::new(),
            already_resolved: false,
            tainted: false,
            is_handled: false,
            realm_tag: 0,
        }))
    }

    /// The `Cell::Promise` holding the state of the promise at `handle`: the
    /// cell itself for a promise, or for a **Promise subclass** instance
    /// (`class P extends Promise`) the backing `Cell::Promise` stored in a
    /// hidden internal slot, so every promise operation
    /// (then/resolve/reject/combinators/microtasks) works on it. `None` for
    /// anything else.
    #[must_use]
    #[inline]
    pub fn promise_cell(&self, handle: Handle) -> Option<Handle> {
        match self.heap.get(handle)? {
            Cell::Promise(_) => Some(handle),
            Cell::Object(_) => self.promise_subclass_cell(handle),
            _ => None,
        }
    }

    #[inline(never)]
    fn promise_subclass_cell(&self, handle: Handle) -> Option<Handle> {
        let inner = Handle::from_raw(self.get_property(handle, PROMISE_STATE_SLOT)?.as_handle()?);
        matches!(self.heap.get(inner)?, Cell::Promise(_)).then_some(inner)
    }

    /// Whether `handle` is a promise (or a Promise subclass instance): it has
    /// a `[[PromiseState]]`.
    #[must_use]
    #[inline]
    pub fn is_promise(&self, handle: Handle) -> bool {
        self.promise_cell(handle).is_some()
    }

    /// The state of the promise at `handle` (see [`promise_cell`](Self::promise_cell)).
    #[must_use]
    #[inline]
    pub fn promise_state(&self, handle: Handle) -> Option<&crate::cell::PromiseState> {
        let cell = self.promise_cell(handle)?;
        self.heap.get(cell)?.as_promise()
    }

    /// The state of the promise at `handle`, mutably (through the heap's
    /// write barrier: the state may come to hold young handles).
    #[inline]
    pub fn promise_state_mut(&mut self, handle: Handle) -> Option<&mut crate::cell::PromiseState> {
        let cell = self.promise_cell(handle)?;
        self.heap.get_mut(cell)?.as_promise_mut()
    }

    /// The string at `handle` as a `String`, or `None` if it is not a string
    /// (or the handle is stale).
    #[must_use]
    pub fn string_value(&self, handle: Handle) -> Option<alloc::string::String> {
        Some(self.heap.get(handle)?.as_str()?.materialize())
    }

    /// Whether `handle` refers to a string cell — an O(1) *type test*.
    ///
    /// Prefer this over `string_value(h).is_some()`, which materializes the whole
    /// rope just to throw it away: for a string built by repeated `+=` that turns
    /// each type test into a full copy, making the concatenation quadratic.
    #[must_use]
    pub fn is_string_handle(&self, handle: Handle) -> bool {
        self.heap.get(handle).is_some_and(|c| c.as_str().is_some())
    }

    /// Whether `typeof` of the value at `handle` is `"string"`: exactly
    /// [`type_of_value`](Self::type_of_value)`(handle) == "string"`, decided
    /// without its exotic-object probes. A string cell is `"string"` unless an
    /// auxiliary property object gives it the bound-function or VM-closure
    /// marker; a non-string cell never is.
    #[must_use]
    #[inline(always)]
    pub fn typeof_is_string(&self, handle: Handle) -> bool {
        if !matches!(self.heap.get_hot(handle), Some(Cell::Str(_))) {
            return false;
        }
        // (Only a string cell given an auxiliary object can carry a function
        // marker; until one is, `str_special` stays clear.)
        (!self.str_special && builtins_fast::str_plain_on()) || self.typeof_is_string_aux(handle)
    }

    /// [`typeof_is_string`](Self::typeof_is_string) of a string cell, once
    /// some string cell has an auxiliary object.
    #[inline(never)]
    fn typeof_is_string_aux(&self, handle: Handle) -> bool {
        !self.aux_props.contains_key(&handle.to_raw())
            || self.type_of_value(NanBox::handle(handle.to_raw())) == "string"
    }

    /// The array elements at `handle`, or `None` if it is not an array.
    #[must_use]
    pub fn array_elements(&self, handle: Handle) -> Option<&[NanBox]> {
        self.heap.get(handle)?.as_array()
    }

    /// Whether `handle` refers to an array.
    #[must_use]
    pub fn is_array(&self, handle: Handle) -> bool {
        self.heap.get(handle).and_then(Cell::as_array).is_some()
    }

    /// Whether `handle` is a bytecode-VM closure ([`Cell::VmFunction`]).
    #[must_use]
    pub fn is_vm_function(&self, handle: Handle) -> bool {
        matches!(self.heap.get(handle), Some(Cell::VmFunction { .. }))
    }

    /// Whether `handle` is a bytecode-VM function *value*: a closure
    /// ([`Cell::VmFunction`]) or a VM class constructor — an ordinary object the
    /// VM tags with the reserved `\0vmfn` marker so it reports `typeof`
    /// `"function"`.
    #[must_use]
    pub fn is_vm_function_value(&self, handle: Handle) -> bool {
        self.is_vm_function(handle) || self.get_property(handle, "\u{0}vmfn").is_some()
    }

    /// Allocates a bytecode-VM closure over function-table entry `func`
    /// capturing `captures`.
    pub fn new_vm_function(&mut self, func: u32, captures: Vec<NanBox>) -> Handle {
        self.heap.alloc(Cell::VmFunction {
            func,
            owes_proto: false,
            realm: 0,
            captures: captures.into(),
        })
    }

    /// [`new_vm_function`](Self::new_vm_function) over a slice of captures
    /// (a small closure's stay inline in its cell: no other allocation).
    pub fn new_vm_function_from(&mut self, func: u32, captures: &[NanBox]) -> Handle {
        self.heap.alloc(Cell::VmFunction {
            func,
            owes_proto: false,
            realm: 0,
            captures: crate::cell::Captures::from_slice(captures),
        })
    }

    /// Replaces the captured values of the VM closure at `handle` (a snapshot
    /// restore fills them in once every referenced cell exists).
    pub fn set_vm_function_captures(&mut self, handle: Handle, new: Vec<NanBox>) {
        if let Some(Cell::VmFunction { captures, .. }) = self.heap.get_mut(handle) {
            *captures = new.into();
            // Compiled call sites memoize a closure's captures buffer under
            // the prototype epoch (`jit::CallMemo`).
            crate::object::bump_proto_epoch();
        }
    }

    /// Records the `name`/`length` and source text of VM function ids
    /// `self.vm_fn_meta.len()..` of `protos` (a shared function table only
    /// grows).
    pub fn register_vm_fn_meta(&mut self, protos: &[crate::nbvm::FnProto]) {
        let have = self.vm_fn_meta.len();
        for p in protos.iter().skip(have) {
            // (Installed in the running realm, the realm it runs in.)
            p.tier.set_home(self.running_realm);
            // (The collector roots no bytecode constant: `nbvm::vm_safepoint`.)
            debug_assert!(
                p.ops.iter().all(
                    |op| !matches!(op, crate::nbvm::Op::LoadConst { value, .. } if value.is_handle())
                ),
                "a bytecode constant is a heap handle"
            );
            let h = self.new_string(&p.name);
            self.vm_fn_meta.push((h, p.length as u32));
            self.vm_fn_source.push(p.source.clone());
            self.vm_fn_pos
                .push(crate::nbvm::stack_trace::FnDebug::of(p));
        }
    }

    /// The `name` (a string handle) of VM function id `func`.
    #[must_use]
    pub fn vm_fn_name(&self, func: u32) -> Option<Handle> {
        self.vm_fn_meta.get(func as usize).map(|(n, _)| *n)
    }

    /// The synthesized own `length`/`name` of the VM closure at `handle`: a
    /// non-writable, non-enumerable, configurable data property — unless a
    /// physical own slot shadows it or it was deleted.
    #[must_use]
    pub fn vm_fn_meta_value(&self, handle: Handle, key: &str) -> Option<NanBox> {
        if key != "length" && key != "name" {
            return None;
        }
        let Some(Cell::VmFunction { func, .. }) = self.heap.get(handle) else {
            return None;
        };
        let aux = self.aux_obj(handle);
        if let Some(o) = aux
            && (o.contains(key)
                || o.accessor(key).is_some()
                || fn_meta_tombstone(key).is_some_and(|t| o.contains(t)))
        {
            return None;
        }
        let (name, len) = self.vm_fn_meta.get(*func as usize)?;
        Some(if key == "length" {
            NanBox::number(f64::from(*len))
        } else {
            NanBox::handle(name.to_raw())
        })
    }

    /// The function-table index and captured cells of the VM closure at
    /// `handle`, if it is one.
    #[must_use]
    pub fn vm_function(&self, handle: Handle) -> Option<(u32, &[NanBox])> {
        match self.heap.get(handle) {
            Some(Cell::VmFunction { func, captures, .. }) => Some((*func, captures)),
            _ => None,
        }
    }

    /// The own property names of the object at `handle`, in insertion order, or
    /// `None` if it is not an object.
    #[must_use]
    pub fn object_keys(&self, handle: Handle) -> Option<Vec<alloc::string::String>> {
        let obj = self.heap.get(handle)?.as_object()?;
        Some(
            obj.enumerable_keys()
                .iter()
                // Private fields (`#`-prefixed) and symbol/internal keys
                // (`\0`-prefixed) are never enumerable, so they stay out of
                // `Object.keys`, spread, `for-in`, and JSON. Methods are marked
                // hidden via `enumerable_keys`.
                .filter(|s| !is_internal_key(s))
                .map(|s| alloc::string::String::from(*s))
                .collect(),
        )
    }

    /// Enumerable named keys held in a handle's **auxiliary** object — the named
    /// properties an array/function/native carries alongside its elements (e.g.
    /// `arr.custom = …`, or a regex match result's `index`/`input`). Empty if none.
    #[must_use]
    pub fn aux_named_keys(&self, handle: Handle) -> Vec<alloc::string::String> {
        let Some(aux) = self.aux_props.get(&handle.to_raw()) else {
            return alloc::vec::Vec::new();
        };
        let Some(obj) = self.heap.get(*aux).and_then(Cell::as_object) else {
            return alloc::vec::Vec::new();
        };
        let mut keys: Vec<alloc::string::String> = obj
            .enumerable_keys()
            .iter()
            .filter(|s| !is_internal_key(s))
            .map(|s| alloc::string::String::from(*s))
            .collect();
        self.order_vm_fn_keys(handle, &mut keys);
        keys
    }

    /// A VM closure's own-key order: integer indices first, then `length` and
    /// `name` — synthesized, or a physical slot that redefined them in place
    /// (one deleted and re-added keeps its later position) — then the rest.
    fn order_vm_fn_keys(&self, handle: Handle, keys: &mut Vec<alloc::string::String>) {
        if !matches!(self.heap.get(handle), Some(Cell::VmFunction { .. })) {
            return;
        }
        let aux = self.aux_obj(handle);
        let mut front = Vec::new();
        for k in ["length", "name"] {
            let deleted = aux.is_some_and(|o| fn_meta_tombstone(k).is_some_and(|t| o.contains(t)));
            if !deleted && let Some(i) = keys.iter().position(|x| x == k) {
                front.push(keys.remove(i));
            }
        }
        let at = keys
            .iter()
            .position(|k| {
                k.parse::<u32>()
                    .map_or(true, |n| alloc::format!("{n}") != *k)
            })
            .unwrap_or(keys.len());
        for (j, k) in front.into_iter().enumerate() {
            keys.insert(at + j, k);
        }
    }

    /// Own **enumerable** Symbol keys (the `\0sym:` internal names) held in a
    /// handle's auxiliary object — the aux-store counterpart of
    /// [`Self::object_keys_with_symbols`], for the non-object exotics (array,
    /// function, typed array) that keep their symbol properties there.
    #[must_use]
    pub fn aux_enumerable_symbol_keys(&self, handle: Handle) -> Vec<alloc::string::String> {
        let Some(aux) = self.aux_props.get(&handle.to_raw()) else {
            return alloc::vec::Vec::new();
        };
        let Some(obj) = self.heap.get(*aux).and_then(Cell::as_object) else {
            return alloc::vec::Vec::new();
        };
        obj.enumerable_keys()
            .iter()
            .filter(|s| s.starts_with("\u{0}sym:"))
            .map(|s| alloc::string::String::from(*s))
            .collect()
    }

    /// Own enumerable keys **including** symbol keys (the `\0sym:` internal
    /// names), excluding only private (`#`) fields — for `Object.assign` and
    /// spread, which copy own enumerable string *and* symbol properties.
    #[must_use]
    pub fn object_keys_with_symbols(&self, handle: Handle) -> Vec<alloc::string::String> {
        self.heap
            .get(handle)
            .and_then(Cell::as_object)
            .map(|obj| {
                obj.enumerable_keys()
                    .iter()
                    // Keep public string keys (incl. a name literally starting with
                    // `#`, e.g. a computed `["#x"]` field) and Symbol keys (the
                    // `\u{0}sym:` sentinel), but drop every other engine-internal
                    // slot (private elements, generator state, wrapper boxes, …).
                    .filter(|s| !is_internal_key(s) || s.starts_with("\u{0}sym:"))
                    .map(|s| alloc::string::String::from(*s))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// All raw own keys (including non-enumerable and the `\0sym:` symbol names)
    /// held in a handle's **auxiliary** object — the side store where a non-object
    /// cell (typed array, array, function) keeps its named/symbol properties. Empty
    /// if the handle has no aux object. Complements [`Self::object_all_keys`], which
    /// only sees keys on a genuine object *cell*: these two together give the full
    /// own-key set for `[[OwnPropertyKeys]]` on an integer-indexed exotic / array /
    /// function whose symbol keys would otherwise be dropped.
    #[must_use]
    pub fn aux_all_keys(&self, handle: Handle) -> Vec<alloc::string::String> {
        self.aux_obj(handle)
            .map(|obj| {
                obj.all_keys()
                    .iter()
                    .map(|s| alloc::string::String::from(*s))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// All own property keys (data and accessor, including non-enumerable) —
    /// for reflection that ignores enumerability (`getOwnPropertySymbols`).
    #[must_use]
    pub fn object_all_keys(&self, handle: Handle) -> Vec<alloc::string::String> {
        self.heap
            .get(handle)
            .and_then(Cell::as_object)
            .map(|obj| {
                obj.all_keys()
                    .iter()
                    .map(|s| alloc::string::String::from(*s))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The names of the object's accessor (getter/setter) properties.
    #[must_use]
    pub fn object_accessor_keys(&self, handle: Handle) -> Vec<alloc::string::String> {
        self.heap
            .get(handle)
            .and_then(Cell::as_object)
            .map(|o| {
                o.accessor_keys()
                    .iter()
                    .map(|s| alloc::string::String::from(*s))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// All own string property names (including non-enumerable ones such as
    /// methods, but not private `#` fields) — for `Object.getOwnPropertyNames`.
    pub fn own_property_names(&self, handle: Handle) -> Option<Vec<alloc::string::String>> {
        // A **String exotic object**'s `[[OwnPropertyKeys]]`: the index keys
        // `"0".."length-1"` (ascending), then `"length"`, then any wrapper named
        // own properties (a `defineProperty` on a `new String(...)`).
        if let Some(slen) = self.string_object_len(handle) {
            // Integer-index keys (the string's own `"0".."length-1"` plus any extra
            // canonical index defined on the wrapper, e.g. `str[5] = …`) enumerate
            // ascending *before* `"length"`; non-index named keys follow it.
            let mut index_keys: Vec<u32> =
                (0..slen).filter_map(|i| u32::try_from(i).ok()).collect();
            let mut named: Vec<alloc::string::String> = Vec::new();
            if let Some(obj) = self.heap.get(handle).and_then(Cell::as_object) {
                for k in obj.ordered_keys() {
                    if is_internal_key(k) || k == "length" {
                        continue;
                    }
                    if let Ok(n) = k.parse::<u32>()
                        && n != u32::MAX
                        && alloc::format!("{n}").as_str() == k
                    {
                        if (n as usize) >= slen && !index_keys.contains(&n) {
                            index_keys.push(n);
                        }
                        continue;
                    }
                    named.push(alloc::string::String::from(k));
                }
            }
            index_keys.sort_unstable();
            let mut names: Vec<alloc::string::String> =
                index_keys.iter().map(|i| alloc::format!("{i}")).collect();
            names.push(alloc::string::String::from("length"));
            names.extend(named);
            return Some(names);
        }
        if let Some(obj) = self.heap.get(handle)?.as_object() {
            // `[[OwnPropertyKeys]]` order: integer indices ascending, then the rest in
            // insertion order (so `getOwnPropertyNames`/`Reflect.ownKeys` match `keys`).
            return Some(
                obj.ordered_keys()
                    .iter()
                    .filter(|s| !is_internal_key(s))
                    .map(|s| alloc::string::String::from(*s))
                    .collect(),
            );
        }
        // An array's own keys: its indices (ascending), then `length`, then any
        // aux-stored named properties — matching `[[OwnPropertyKeys]]` for an Array.
        if let Some(a) = self.heap.get(handle).and_then(Cell::as_array) {
            // Dense present indices (holes are absent — excluded), as a set so an
            // accessor-at-index (stored in the aux map, punched to a dense hole)
            // is not duplicated.
            let dense_len = a.len();
            let mut index_keys: Vec<u32> = (0..dense_len)
                .filter(|&i| !a[i].is_hole())
                .filter_map(|i| u32::try_from(i).ok())
                .collect();
            // Aux-stored properties split into integer-index keys (which join the
            // element keys, ascending) and ordinary named keys (which follow
            // `length`), per the array exotic `[[OwnPropertyKeys]]` ordering.
            let mut named: Vec<alloc::string::String> = Vec::new();
            if let Some(aux) = self.aux_obj(handle) {
                for k in aux.all_keys().iter().filter(|s| !is_internal_key(s)) {
                    // A canonical array-index key (`"0".."4294967294"`, no leading
                    // zeros) is an element key; anything else is a named key.
                    if let Ok(n) = k.parse::<u32>()
                        && n != u32::MAX
                        && alloc::format!("{n}") == **k
                    {
                        if !index_keys.contains(&n) {
                            index_keys.push(n);
                        }
                    } else {
                        named.push(alloc::string::String::from(*k));
                    }
                }
            }
            index_keys.sort_unstable();
            let mut names: Vec<alloc::string::String> =
                index_keys.iter().map(|i| alloc::format!("{i}")).collect();
            names.push(alloc::string::String::from("length"));
            names.extend(named);
            return Some(names);
        }
        // A typed array's own keys are its integer indices `0..length` (ascending),
        // followed by any aux-stored named properties — matching the integer-indexed
        // exotic `[[OwnPropertyKeys]]` (10.4.5.6).
        if let Some(len) = self.typed_len(handle) {
            let mut names: Vec<alloc::string::String> =
                (0..len).map(|i| alloc::format!("{i}")).collect();
            if let Some(aux) = self.aux_obj(handle) {
                for k in aux.ordered_keys().iter().filter(|s| !is_internal_key(s)) {
                    names.push(alloc::string::String::from(*k));
                }
            }
            return Some(names);
        }
        // A RegExp instance's own keys: its integer-index aux keys (ascending), then
        // the own data property `lastIndex` (present on every RegExp — synthesized
        // from the compact cell field unless materialized into the aux object), then
        // any aux-stored named properties (`re.foo = …`) in insertion order.
        if matches!(self.heap.get(handle), Some(Cell::RegExp { .. })) {
            let mut index_keys: Vec<u32> = Vec::new();
            let mut named: Vec<alloc::string::String> = Vec::new();
            if let Some(aux) = self.aux_obj(handle) {
                for k in aux.ordered_keys().iter().filter(|s| !is_internal_key(s)) {
                    if let Ok(n) = k.parse::<u32>()
                        && n != u32::MAX
                        && alloc::format!("{n}") == **k
                    {
                        index_keys.push(n);
                    } else if *k != "lastIndex" {
                        // `lastIndex` is emitted once, in its fixed first-string-key
                        // position, even if materialized into the aux object.
                        named.push(alloc::string::String::from(*k));
                    }
                }
            }
            index_keys.sort_unstable();
            let mut names: Vec<alloc::string::String> =
                index_keys.iter().map(|i| alloc::format!("{i}")).collect();
            names.push(alloc::string::String::from("lastIndex"));
            names.extend(named);
            return Some(names);
        }
        // A native / bound-native / VM-function cell keeps its own named properties
        // (e.g. a built-in function's `name`/`length`) in its auxiliary object.
        if matches!(
            self.heap.get(handle),
            Some(
                Cell::Native(_)
                    | Cell::HostFn(_)
                    | Cell::BoundNative { .. }
                    | Cell::VmFunction { .. }
            )
        ) {
            let mut names = Vec::new();
            let aux = self.aux_obj(handle);
            // A VM closure's `length`/`name` come first (spec order): the
            // synthesized ones, and a redefinition of one (`static length()`)
            // that never deleted it keeps its original position.
            let vm_fn = matches!(self.heap.get(handle), Some(Cell::VmFunction { .. }));
            for k in ["length", "name"] {
                let redefined = vm_fn
                    && aux.is_some_and(|o| {
                        (o.contains(k) || o.accessor(k).is_some())
                            && !fn_meta_tombstone(k).is_some_and(|t| o.contains(t))
                    });
                if redefined || self.vm_fn_meta_value(handle, k).is_some() {
                    names.push(alloc::string::String::from(k));
                }
            }
            if let Some(aux) = aux {
                // `[[OwnPropertyKeys]]` order: integer indices ascending, then the
                // rest in insertion order. `name`/`length` are stored as ordinary
                // named keys, so `ordered_keys` already yields the spec order.
                for k in aux.ordered_keys().iter().filter(|s| !is_internal_key(s)) {
                    if !names.iter().any(|n| n == k) {
                        names.push(alloc::string::String::from(*k));
                    }
                }
            }
            self.order_vm_fn_keys(handle, &mut names);
            return Some(names);
        }
        None
    }

    /// The `[[Prototype]]` handle of the object at `handle`, if any. For a
    /// callable cell with no inline object part (a native / bound native), this
    /// is the explicit link recorded by [`set_native_proto`](Realm::set_native_proto)
    /// — so `Object.getPrototypeOf(Int8Array)` resolves to the shared
    /// `%TypedArray%` intrinsic rather than `null`.
    #[must_use]
    pub fn object_proto(&self, handle: Handle) -> Option<Handle> {
        let cell = self.heap.get(handle);
        if let Some(obj) = cell.and_then(Cell::as_object) {
            return obj.proto();
        }
        if let Some(p) = self.native_protos.get(&handle.to_raw()).copied() {
            return Some(p);
        }
        // A cell without an inline object part whose `[[Prototype]]` was set to
        // `null` (see `set_object_proto`).
        if self.has_explicit_null_proto(handle) {
            return None;
        }
        // A created realm's VM closure with no explicit link (see
        // `realm_defaults`).
        if !self.realm_defaults.is_empty()
            && matches!(cell, Some(Cell::VmFunction { .. }))
            && let Some(p) = self
                .realm_defaults
                .get(usize::from(self.fn_realm_no(handle)))
                .and_then(|d| d.fn_proto)
        {
            return Some(p);
        }
        // A VM closure with no explicit link (see `vm_fn_default_proto`):
        // the commonest of these cells, tested first (none of the kinds
        // below is one).
        if let Some(p) = self.vm_fn_default_proto
            && matches!(cell, Some(Cell::VmFunction { .. }))
        {
            if self.callable_null_protos.contains(&handle.to_raw()) {
                return None;
            }
            return Some(p);
        }
        // A Map/Set made by its default constructor (see `coll_default`,
        // `realm_defaults`).
        if let Some(Cell::Collection {
            default_proto: tag @ 1..,
            is_set,
            ..
        }) = cell
        {
            return self.coll_default_of_tag(*tag, *is_set).map(|(_, p)| p);
        }
        // A created realm's RegExp or promise with no explicit link, by its
        // tag (see `realm_defaults`).
        match cell {
            Some(Cell::RegExp { .. }) if !self.realm_defaults.is_empty() => {
                if let Some(p) = self.created_regexp_default(handle) {
                    return Some(p);
                }
            }
            Some(Cell::Promise(s)) if s.realm_tag != 0 => {
                return self
                    .defaults_of_tag(s.realm_tag)
                    .and_then(|d| d.promise_proto);
            }
            _ => {}
        }
        // A RegExp with no explicit link (see `regexp_default_proto`).
        if let Some(p) = self.regexp_default_proto
            && matches!(cell, Some(Cell::RegExp { .. }))
        {
            return Some(p);
        }
        // A Promise with no explicit link (see `promise_default_proto`).
        if let Some(p) = self.promise_default_proto
            && matches!(cell, Some(Cell::Promise(_)))
        {
            return Some(p);
        }
        // The commonest remaining case first (the last test below, which no
        // other test in between accepts): a dense array, the first realm's
        // or a created realm's (`realm_defaults`) by its record.
        if let Some(Cell::Array(a)) = cell {
            return match a.proto_tag() {
                crate::cell::ARRAY_PROTO_MAIN | crate::cell::ARRAY_PROTO_SET => {
                    self.root_array_proto
                }
                t => self.array_default_of_tag(t),
            };
        }
        // A Symbol primitive's `[[Prototype]]` is `%Symbol.prototype%`.
        if matches!(cell, Some(Cell::Symbol { .. })) {
            return self.symbol_proto_intrinsic;
        }
        // A String primitive's `[[Prototype]]` is `%String.prototype%`, so a
        // property the program adds there (`String.prototype.foo = …`, or an
        // accessor installed with `Object.defineProperty`) resolves through
        // `"s".foo` — `GetV` boxes the primitive, and the box's chain starts at
        // `%String.prototype%`.
        if self.is_string_handle(handle) {
            return self.string_proto_intrinsic;
        }
        // A BigInt primitive's `[[Prototype]]` is `%BigInt.prototype%` (so
        // `Object.prototype.toString.call(1n)` reads its `@@toStringTag` →
        // "BigInt", and `(1n).toString`/`valueOf` resolve).
        if matches!(cell, Some(Cell::BigInt(_))) {
            return self.bigint_proto_intrinsic;
        }
        // An ordinary/native callable with no explicit override and no inline
        // object part has `[[Prototype]] === %Function.prototype%` (unless it was
        // explicitly set to `null`).
        if matches!(
            cell,
            Some(Cell::Native(_) | Cell::HostFn(_) | Cell::BoundNative { .. })
        ) {
            if self.callable_null_protos.contains(&handle.to_raw()) {
                return None;
            }
            // A created realm's built-in: its own `%Function.prototype%`
            // (`realm_defaults`), whichever realm runs.
            if !self.realm_defaults.is_empty()
                && let Some(p) = self
                    .realm_defaults
                    .get(usize::from(self.fn_realm_no(handle)))
                    .and_then(|d| d.fn_proto)
            {
                return Some(p);
            }
            return self.function_proto_intrinsic;
        }
        // A dense `Cell::Array` with no explicit override and no inline object part
        // has `[[Prototype]] === %Array.prototype%` (unless set to `null`).
        if matches!(self.heap.get(handle), Some(Cell::Array(_))) {
            if self.callable_null_protos.contains(&handle.to_raw()) {
                return None;
            }
            // The *first* realm's `%Array.prototype%`, not whichever realm happens
            // to be running: an array created in another realm carries an explicit
            // `native_protos` stamp (checked above) instead.
            return self.root_array_proto;
        }
        None
    }

    /// Whether `handle` — a cell with no inline object part (an array, a
    /// callable, a Map, …) — had its `[[Prototype]]` explicitly set to `null`,
    /// so a lookup on it must not fall back to its kind's intrinsic prototype.
    #[must_use]
    pub fn has_explicit_null_proto(&self, handle: Handle) -> bool {
        !self.callable_null_protos.is_empty()
            && self.callable_null_protos.contains(&handle.to_raw())
    }

    /// Whether the realm's `Object.prototype` still carries the Annex B
    /// `__proto__` accessor pair. `delete Object.prototype.__proto__` (or
    /// redefining it as a data property) removes it, after which `obj.__proto__`
    /// is an ordinary property in every respect — reads yield `undefined` and
    /// writes create an own data property.
    pub fn proto_accessor_installed(&self) -> bool {
        let Some(target) = self.default_object_proto else {
            return true; // realm not fully wired; preserve legacy behaviour
        };
        self.accessor(target, "__proto__").is_some()
    }

    /// Whether `handle`'s prototype chain reaches the realm's `Object.prototype`
    /// — i.e. whether it inherits `Object.prototype`'s accessors (notably the
    /// `__proto__` getter/setter). A null-prototype object such as a module
    /// namespace exotic or `Object.create(null)` does *not*, so `obj.__proto__`
    /// on it is an ordinary (absent) property lookup yielding `undefined` rather
    /// than the `[[Prototype]]` link.
    pub fn inherits_object_proto(&self, handle: Handle) -> bool {
        let Some(target) = self.default_object_proto else {
            return true; // realm not fully wired; preserve legacy behaviour
        };
        let mut cur = self.object_proto(handle);
        let mut guard = 0u32;
        while let Some(h) = cur {
            if h == target {
                return true;
            }
            guard += 1;
            if guard > 10_000 {
                break;
            }
            cur = self.object_proto(h);
        }
        false
    }

    /// Sets the `[[Prototype]]` of the object at `handle`.
    pub fn set_object_proto(&mut self, handle: Handle, proto: Option<Handle>) -> bool {
        if let Some(obj) = self.heap.get_mut(handle).and_then(Cell::as_object_mut) {
            obj.set_proto(proto);
            if let Some(p) = proto {
                self.write_barrier(handle, NanBox::handle(p.to_raw()));
            }
            return true;
        }
        // A callable cell (function / native / bound native / class), a dense
        // array, or a typed-array view has no inline object part; record its
        // `[[Prototype]]` override in the side table so `Object.getPrototypeOf`
        // reflects it (and `[[HasProperty]]`/`[[Get]]` walk the new chain). Typed
        // arrays already store their intrinsic proto here via `set_native_proto`.
        if self.is_callable_cell(handle)
            || self.is_vm_function(handle)
            || self.typed_kind(handle).is_some()
            || matches!(
                self.heap.get(handle),
                Some(
                    Cell::Array(_)
                        | Cell::Promise(_)
                        | Cell::Date(_)
                        | Cell::RegExp { .. }
                        | Cell::Collection { .. }
                        | Cell::Bytes(_)
                )
            )
        {
            self.cell_link_changed(handle);
            self.mark_array_proto_set(handle);
            self.note_typed_proto(handle, proto);
            self.clear_collection_default_proto(handle);
            match proto {
                Some(p) => {
                    self.native_protos.insert(handle.to_raw(), p);
                    self.gc_side_log.push(handle.to_raw());
                    self.callable_null_protos.remove(&handle.to_raw());
                    self.write_barrier(handle, NanBox::handle(p.to_raw()));
                }
                None => {
                    // An explicit `null` prototype: a removed `native_protos` entry
                    // would re-default to `%Function.prototype%`, so track null.
                    self.native_protos.remove(&handle.to_raw());
                    self.callable_null_protos.insert(handle.to_raw());
                    self.gc_side_log.push(handle.to_raw());
                }
            }
            return true;
        }
        false
    }

    /// Swaps *all* per-handle state between `a` and `b` — the heap cell plus every
    /// handle-keyed side table (named props of non-object cells, native prototype,
    /// class tag, array frozen/sealed/extensible/length flags, length-tracking
    /// view flag). After the call `a` is, in every observable respect, what `b`
    /// was and vice-versa, while both handle *identities* are preserved.
    ///
    /// This is how a class that `extends` a cell-bearing native (`Map`/`Set`/
    /// `Date`/`Array`/typed array/`RegExp`/wrapper/…) is initialized: the derived
    /// instance starts as a placeholder ordinary object threaded as `this`, and
    /// when `super(...)` runs the real native cell is constructed *from the
    /// `super` arguments* (with `new.target` for its prototype) and transplanted
    /// into the placeholder handle — so the `super(...)` arguments (not the
    /// derived constructor's outer arguments) seed the native, and the shared
    /// `this` handle keeps its identity.
    pub fn swap_cell_state(&mut self, a: Handle, b: Handle) {
        if a.to_raw() == b.to_raw() {
            return;
        }
        // An owing closure's debt is listed under its handle: settle it
        // before the cell changes handles.
        self.materialize_fn_proto(a);
        self.materialize_fn_proto(b);
        if [a, b]
            .iter()
            .any(|&h| matches!(self.heap.get(h), Some(Cell::RegExp { .. })))
        {
            self.regexp_special = true;
        }
        self.heap.swap(a, b);
        // A weak collection's cell changed handles: list both (the registry
        // filters the one no longer weak).
        if self.collection_is_weak(a) || self.collection_is_weak(b) {
            self.note_weak_coll(a);
            self.note_weak_coll(b);
        }
        self.cell_swaps = self.cell_swaps.wrapping_add(1);
        self.regexp_lend_clear();
        self.aux_links_clear(Some([a, b]));
        // A watched object may have moved: retire every validated chain.
        crate::object::bump_proto_epoch();
        let (ka, kb) = (a.to_raw(), b.to_raw());
        self.gc_side_log.extend([ka, kb]);
        self.aux_props.swap_entries(ka, kb);
        self.native_protos.swap_entries(ka, kb);
        swap_map_entry(&mut self.native_class_tags, ka, kb);
        swap_map_entry(&mut self.sparse_array_lengths, ka, kb);
        swap_set_entry(&mut self.frozen_arrays, ka, kb);
        swap_set_entry(&mut self.sealed_arrays, ka, kb);
        swap_set_entry(&mut self.non_extensible_arrays, ka, kb);
        swap_set_entry(&mut self.length_tracking_views, ka, kb);
        swap_set_entry(&mut self.nonwritable_array_lengths, ka, kb);
        swap_set_entry(&mut self.callable_null_protos, ka, kb);
    }

    /// The cached `.prototype` object of the `Intl` service constructor with native
    /// dispatch id `ctor_id`, if it has been materialized.
    #[must_use]
    pub fn intl_prototype(&self, ctor_id: u16) -> Option<Handle> {
        self.intl_protos.get(&ctor_id).copied()
    }

    /// Records the `.prototype` object of the `Intl` service constructor with native
    /// dispatch id `ctor_id` (so instances can link to it and `Intl.X.prototype`
    /// reads return the same object).
    pub fn set_intl_prototype(&mut self, ctor_id: u16, proto: Handle) {
        self.intl_protos.insert(ctor_id, proto);
    }

    /// Removes and returns the entire `Intl` service `.prototype` cache. Used by
    /// `$262.createRealm` to swap the map per realm: each realm builds (and reads)
    /// its own distinct set of `%Intl.X.prototype%` intrinsics, keyed by the same
    /// ctor ids, so the map must be swapped rather than shared.
    pub fn take_intl_protos(&mut self) -> alloc::collections::BTreeMap<u16, Handle> {
        core::mem::take(&mut self.intl_protos)
    }

    /// Installs `map` as the active `Intl` service `.prototype` cache, returning the
    /// previous one (swap semantics — see [`take_intl_protos`](Self::take_intl_protos)).
    pub fn replace_intl_protos(
        &mut self,
        map: alloc::collections::BTreeMap<u16, Handle>,
    ) -> alloc::collections::BTreeMap<u16, Handle> {
        core::mem::replace(&mut self.intl_protos, map)
    }

    /// Allocates an empty object whose `[[Prototype]]` is `proto` (`Object.create`).
    pub fn new_object_with_proto(&mut self, proto: Option<Handle>) -> Handle {
        // The `[[Prototype]]` goes in before the object reaches the heap: a
        // brand-new object is young, so there is no old→young edge for the
        // write barrier to record (and no object to look up again).
        let mut obj = Object::new(Rc::clone(&self.root_shape));
        obj.set_proto(proto);
        let h = self.heap.alloc(Cell::Object(obj));
        if let (Some(p), Some(marker)) = (proto, self.incremental.as_mut()) {
            marker.mark_grey(p);
        }
        h
    }

    /// Freezes the object at `handle` (`Object.freeze`); returns whether it was
    /// an object.
    pub fn freeze_object(&mut self, handle: Handle) -> bool {
        // An array carries no inline object part — track frozen-ness aside. Frozen
        // implies sealed and non-extensible.
        if self.heap.get(handle).and_then(Cell::as_array).is_some() {
            self.mark_array_side_state(handle);
            self.frozen_arrays.insert(handle.to_raw());
            self.gc_side_log.push(handle.to_raw());
            self.sealed_arrays.insert(handle.to_raw());
            self.gc_side_log.push(handle.to_raw());
            self.non_extensible_arrays.insert(handle.to_raw());
            self.gc_side_log.push(handle.to_raw());
            // Named (non-index) properties live in the aux object; freeze them too
            // (non-writable + non-configurable) so `verifyProperty` sees them frozen.
            if let Some(aux) = self.aux_for_write(handle)
                && let Some(obj) = self.heap.get_mut(aux).and_then(Cell::as_object_mut)
            {
                obj.freeze();
            }
            return true;
        }
        if let Some(obj) = self.heap.get_mut(handle).and_then(Cell::as_object_mut) {
            obj.freeze();
            return true;
        }
        // An aux-backed cell (function/Date/typed array/RegExp/…) keeps its
        // properties in the aux object; freeze that (create it if absent so a
        // property-less callable/Date is still frozen = non-extensible).
        let aux = self.aux_object(handle);
        if let Some(obj) = self.heap.get_mut(aux).and_then(Cell::as_object_mut) {
            obj.freeze();
            return true;
        }
        false
    }

    /// Whether the value at `handle` is a frozen object or array.
    #[must_use]
    pub fn is_frozen(&self, handle: Handle) -> bool {
        // Array integrity is tracked via the side registry.
        if self.heap.get(handle).and_then(Cell::as_array).is_some() {
            return self.frozen_arrays.contains(&handle.to_raw());
        }
        // A cached `Object.freeze` flag is a fast `true`.
        if let Some(o) = self.heap.get(handle).and_then(Cell::as_object) {
            if o.is_frozen() {
                return true;
            }
        } else if self
            .aux_obj(handle)
            .is_some_and(crate::object::Object::is_frozen)
        {
            return true;
        }
        // Otherwise compute `TestIntegrityLevel(frozen)`: an object made rigid via
        // `preventExtensions` + per-property `defineProperty` (never
        // `Object.freeze`) — or one with no own properties — must also qualify.
        self.test_integrity_level(handle, true)
    }

    /// `TestIntegrityLevel(O, level)` (7.3.16): a non-extensible object all of
    /// whose own properties are non-configurable — and, when `frozen`, whose every
    /// own *data* property is also non-writable. Computed from live attributes so an
    /// object never passed to `Object.seal`/`freeze` is still classified correctly.
    #[must_use]
    fn test_integrity_level(&self, handle: Handle, frozen: bool) -> bool {
        // Only a genuine object-like cell can be frozen/sealed. A primitive, a
        // free slot, or a stale (post-compaction) handle is never "frozen" — guard
        // against `is_extensible`'s `false`-for-unknown default reporting one so.
        let objectlike = matches!(
            self.heap.get(handle),
            Some(
                Cell::Object(_)
                    | Cell::Array(_)
                    | Cell::TypedArray { .. }
                    | Cell::RegExp { .. }
                    | Cell::Date(_)
                    | Cell::Collection { .. }
                    | Cell::Promise(_)
                    | Cell::VmFunction { .. }
                    | Cell::Native(_)
                    | Cell::HostFn(_)
                    | Cell::BoundNative { .. }
            )
        );
        if !objectlike {
            return false;
        }
        if self.is_extensible(handle) {
            return false;
        }
        let mut keys = self.own_property_names(handle).unwrap_or_default();
        keys.extend(self.object_accessor_keys(handle));
        keys.extend(
            self.object_all_keys(handle)
                .into_iter()
                .filter(|k| k.starts_with("\u{0}sym:")),
        );
        for key in keys {
            if !self.property_is_non_configurable(handle, &key) {
                return false;
            }
            // A data property (no accessor) must be non-writable to be frozen.
            if frozen
                && self.accessor(handle, &key).is_none()
                && !self.property_is_readonly(handle, &key)
            {
                return false;
            }
        }
        true
    }

    /// Whether an integer-indexed accessor has ever been installed on the default
    /// array prototype chain (`%Array.prototype%` / `%Object.prototype%`). When
    /// set, an absent-own array-index `[[Set]]` must walk the prototype chain even
    /// for a pristine-prototype array, so an inherited setter fires.
    #[must_use]
    pub fn proto_index_accessor_dirty(&self) -> bool {
        self.proto_index_accessor_dirty
    }

    /// Whether `handle` is `%Array.prototype%` or `%Function.prototype%`, whose
    /// property writes the VM leaves to the host's general path.
    #[must_use]
    pub fn is_dispatch_tracked_proto(&self, handle: Handle) -> bool {
        Some(handle) == self.array_proto_intrinsic || Some(handle) == self.function_proto_intrinsic
    }

    /// Whether the `length` of the array at `handle` was made non-writable via
    /// `Object.defineProperty(arr, "length", {writable:false})`. An array's
    /// `length` is writable by default.
    #[must_use]
    pub fn array_length_is_readonly(&self, handle: Handle) -> bool {
        // A frozen array's `length` is non-writable too (freeze implies it).
        self.nonwritable_array_lengths.contains(&handle.to_raw())
            || self.frozen_arrays.contains(&handle.to_raw())
    }

    /// Whether `i` is at or past the non-writable `length` of the array at
    /// `handle`: ArrayDefineOwnProperty refuses to add such an index.
    #[must_use]
    pub fn index_past_readonly_length(&self, handle: Handle, i: usize) -> bool {
        !self.nonwritable_array_lengths.is_empty()
            && self.nonwritable_array_lengths.contains(&handle.to_raw())
            && self.array_length(handle).is_some_and(|len| i >= len)
    }

    /// Records (or clears) the non-writable flag for an array's `length`.
    pub fn set_array_length_readonly(&mut self, handle: Handle, readonly: bool) {
        if readonly {
            self.nonwritable_array_lengths.insert(handle.to_raw());
            self.mark_array_side_state(handle);
            self.gc_side_log.push(handle.to_raw());
        } else {
            self.nonwritable_array_lengths.remove(&handle.to_raw());
        }
    }

    /// The length of the array (or typed-array view) at `handle`, or `None` if it
    /// is neither.
    #[must_use]
    pub fn array_length(&self, handle: Handle) -> Option<usize> {
        match self.heap.get(handle)? {
            Cell::Array(a) => {
                let dense = a.len();
                if self.sparse_array_lengths.is_empty() {
                    return Some(dense);
                }
                // A `length` set above the dense capacity (a valid uint32 beyond the
                // storage cap) is recorded as a logical override; report whichever is
                // larger so a later element write (growing the dense `Vec`) still wins.
                Some(
                    self.sparse_array_lengths
                        .get(&handle.to_raw())
                        .map_or(dense, |s| s.len.max(dense)),
                )
            }
            // (An out-of-bounds fixed-length view reports length 0.)
            Cell::TypedArray { .. } => self.typed_len(handle),
            _ => None,
        }
    }

    /// Whether the dense array slot at `index` is a *hole* (an absent index).
    /// `false` for a non-array, an out-of-range index, or a present value.
    #[must_use]
    pub fn array_hole_at(&self, handle: Handle, index: usize) -> bool {
        matches!(
            self.heap.get(handle).and_then(Cell::as_array),
            Some(a) if a.get(index).is_some_and(|e| e.is_hole())
        )
    }

    /// The *present* (non-hole) integer index keys of a dense array, ascending —
    /// the array's own enumerable indices for `Object.keys`/`for-in`/spread/etc.
    /// `None` if `handle` is not a plain array.
    #[must_use]
    pub fn array_present_indices(&self, handle: Handle) -> Option<Vec<usize>> {
        let a = self.heap.get(handle).and_then(Cell::as_array)?;
        Some((0..a.len()).filter(|&i| !a[i].is_hole()).collect())
    }

    /// The present integer index keys that are *enumerable*, ascending — for
    /// `for-in` / `Object.keys` / spread, which skip an index demoted to
    /// `enumerable: false` via `defineProperty`. Identical to
    /// [`array_present_indices`](Realm::array_present_indices) for the common array
    /// with no per-index overrides; the hidden-flag probe is skipped entirely when
    /// the array carries no aux object.
    #[must_use]
    pub fn array_enumerable_indices(&self, handle: Handle) -> Option<Vec<usize>> {
        // An integer-indexed exotic object (a typed array) keeps its elements in
        // the backing buffer rather than an element `Vec`, but its own enumerable
        // keys are still `"0".."length-1"` — so `Object.keys(ta)` and `for (k in
        // ta)` list them. A detached or out-of-bounds view reports length 0.
        if self
            .heap
            .get(handle)
            .is_some_and(|c| c.as_typed_array().is_some())
        {
            return Some((0..self.typed_len(handle).unwrap_or(0)).collect());
        }
        let a = self.heap.get(handle).and_then(Cell::as_array)?;
        // No aux object ⇒ no index was ever demoted ⇒ every present index enumerates.
        let hidden_owner = self.aux_obj(handle);
        let Some(o) = hidden_owner else {
            return Some((0..a.len()).filter(|&i| !a[i].is_hole()).collect());
        };
        let mut indices: Vec<usize> = (0..a.len())
            .filter(|&i| !a[i].is_hole() && !o.is_hidden(&alloc::format!("{i}")))
            .collect();
        // An index stored in the aux object (an accessor, or a sparse element
        // past the dense part) is an integer key too: it takes its ascending
        // place among the element indices, not after them (OrdinaryOwnPropertyKeys).
        if matches!(self.heap.get(handle), Some(Cell::Array(_))) {
            let before = indices.len();
            indices.extend(
                o.enumerable_keys()
                    .iter()
                    .filter_map(|k| canonical_array_index(k))
                    .filter(|&i| i >= a.len() || a[i].is_hole()),
            );
            if indices.len() != before {
                indices.sort_unstable();
                indices.dedup();
            }
        }
        Some(indices)
    }

    /// [`aux_named_keys`](Realm::aux_named_keys) without an array's integer
    /// keys, which [`array_enumerable_indices`](Realm::array_enumerable_indices)
    /// already lists in their ascending place.
    #[must_use]
    pub fn aux_named_keys_after_indices(&self, handle: Handle) -> Vec<alloc::string::String> {
        let mut keys = self.aux_named_keys(handle);
        if matches!(self.heap.get(handle), Some(Cell::Array(_))) {
            keys.retain(|k| canonical_array_index(k).is_none());
        }
        keys
    }

    /// The length of an array's *dense* backing `Vec` (not its logical `length`,
    /// which may be larger for a sparse array). `None` if not a plain array. Used to
    /// tell an in-dense index (a real slot) from a beyond-dense index (a hole or an
    /// aux-stored sparse element that the named `[[Get]]` must resolve).
    #[must_use]
    pub fn array_dense_len(&self, handle: Handle) -> Option<usize> {
        self.heap
            .get(handle)
            .and_then(Cell::as_array)
            .map(|a| a.len())
    }

    /// `arr[index]` — the element at `index`, or `undefined` if out of range or
    /// the cell is not an array (or typed-array view). Takes `&mut self` because a
    /// `BigInt64Array`/`BigUint64Array` element read allocates a `BigInt`.
    pub fn get_element(&mut self, handle: Handle, index: usize) -> NanBox {
        match self.heap.get(handle) {
            Some(Cell::Array(a)) => a.get(index).copied().unwrap_or(NanBox::undefined()),
            Some(Cell::TypedArray { .. }) => {
                self.typed_get(handle, index).unwrap_or(NanBox::undefined())
            }
            // A binding cell is a one-element store.
            Some(Cell::Box(v)) if index == 0 => *v,
            _ => NanBox::undefined(),
        }
    }

    /// Whether the array at `handle` carries *any* index override — a sparse
    /// attribute/accessor side-table entry, or being frozen/sealed. An O(1) gate
    /// so a plain dense array keeps its fast paths (e.g. `sort` reads/writes the
    /// element store directly) while an array with accessor indices takes the
    /// spec-precise `[[Get]]`/`[[Set]]` path.
    #[must_use]
    pub fn array_has_index_overrides(&self, handle: Handle) -> bool {
        let raw = handle.to_raw();
        self.frozen_arrays.contains(&raw)
            || self.sealed_arrays.contains(&raw)
            || self.aux_props.contains_key(&raw)
    }

    /// Whether the array at `handle` has a per-index side table (an accessor or
    /// attribute override on some index). Unlike
    /// [`array_has_index_overrides`](Realm::array_has_index_overrides) it ignores
    /// frozen/sealed, which change writes but not reads: without a side table a
    /// present dense slot *is* the index's `[[Get]]` result.
    #[must_use]
    pub fn array_has_index_side_table(&self, handle: Handle) -> bool {
        self.aux_props.contains_key(&handle.to_raw())
    }

    /// The array-index keys (`0 ..= 2**32 - 2`, canonical decimal) held in the
    /// array's auxiliary store, unsorted: the elements stored past the dense cap
    /// and the indices carrying an accessor or attribute override. Together with
    /// the dense store's non-hole slots they are the array's own indices.
    #[must_use]
    pub fn array_aux_indices(&self, handle: Handle) -> Vec<usize> {
        let Some(o) = self.aux_obj(handle) else {
            return Vec::new();
        };
        o.all_keys()
            .into_iter()
            .filter_map(canonical_array_index)
            .collect()
    }

    /// Whether an absent own index of `handle` is unobservable: every object on
    /// its prototype chain is an ordinary object cell (no proxy, array, typed
    /// array, String wrapper or auxiliary store) without an own array-index
    /// property. Then `HasProperty` of a missing index is `false` and its `Get`
    /// is `undefined`, both with no side effects, so an algorithm may skip it.
    #[must_use]
    pub fn proto_chain_index_free(&self, handle: Handle) -> bool {
        let mut cur = self.object_proto(handle);
        let mut depth = 0u32;
        while let Some(p) = cur {
            depth += 1;
            if depth > 1000 || self.string_object_len(p).is_some() {
                return false;
            }
            match self.heap.get(p) {
                Some(Cell::Object(o)) => {
                    if self.aux_props.contains_key(&p.to_raw())
                        || o.all_keys()
                            .into_iter()
                            .any(|k| canonical_array_index(k).is_some())
                    {
                        return false;
                    }
                }
                // `%Array.prototype%` is itself an (empty) array.
                Some(Cell::Array(a)) => {
                    if a.iter().any(|e| !e.is_hole()) || !self.array_aux_indices(p).is_empty() {
                        return false;
                    }
                }
                _ => return false,
            }
            cur = self.object_proto(p);
        }
        true
    }

    /// Whether the array index `i` carries a *non-default* own attribute or an
    /// accessor — i.e. a `defineProperty` once demoted its writability/enumerability/
    /// configurability or installed a getter/setter, so an `arr[i] = v` write cannot
    /// take the plain dense-store fast path and must consult the descriptor instead.
    ///
    /// Also `true` for an absent index (past the end, or a hole) of a
    /// non-extensible array, where the write would add a property and must fail.
    ///
    /// Returns `false` immediately for the overwhelming common case (no aux object,
    /// not frozen), keeping the dense write path untouched and allocation-free.
    #[must_use]
    pub fn array_index_has_override(&self, handle: Handle, i: usize) -> bool {
        let raw = handle.to_raw();
        // A frozen array makes every index non-writable+non-configurable.
        if self.frozen_arrays.contains(&raw) || self.sealed_arrays.contains(&raw) {
            return true;
        }
        // With a non-writable `length`, an index at or past it cannot be added
        // (ArrayDefineOwnProperty): the write must fail, not grow the array.
        if self.index_past_readonly_length(handle, i) {
            return true;
        }
        // On a non-extensible array, a write to an absent index (past the end,
        // or a hole) would *add* a property: OrdinarySet fails it, a strict
        // assignment throws. The dense store would silently grow or fill it.
        if !self.non_extensible_arrays.is_empty()
            && self.non_extensible_arrays.contains(&raw)
            && self
                .heap
                .get(handle)
                .and_then(Cell::as_array)
                .is_none_or(|a| a.get(i).is_none_or(|v| v.is_hole()))
        {
            return true;
        }
        let Some(aux) = self.aux_props.get(&raw) else {
            return false;
        };
        let Some(o) = self.heap.get(*aux).and_then(Cell::as_object) else {
            return false;
        };
        let key = alloc::format!("{i}");
        o.is_readonly(&key)
            || o.is_hidden(&key)
            || o.is_non_configurable(&key)
            || o.accessor(&key).is_some()
    }

    /// `arr[index] = value` — grows the array with `undefined` holes if `index`
    /// is past the end (per JS). Returns `false` if the cell is not an array.
    pub fn set_element(&mut self, handle: Handle, index: usize, value: NanBox) -> bool {
        // A binding cell is a one-element store.
        if index == 0 && self.box_set(handle, value) {
            return true;
        }
        // A typed-array view writes through to its shared bytes (coercing to the
        // element kind); out-of-bounds writes are silent no-ops, per spec.
        if self.typed_len(handle).is_some() {
            return self.typed_set(handle, index, value);
        }
        // A frozen array rejects all element writes; a sealed / non-extensible array
        // rejects only writes that would grow it (a write to an existing index is
        // still allowed when merely sealed). The frozen/non-extensible registries
        // are empty for the overwhelming majority of arrays, so skip both `BTreeSet`
        // probes in that common case.
        let any_restricted =
            !self.frozen_arrays.is_empty() || !self.non_extensible_arrays.is_empty();
        if any_restricted && self.frozen_arrays.contains(&handle.to_raw()) {
            return false;
        }
        let non_ext = any_restricted && self.non_extensible_arrays.contains(&handle.to_raw());
        if self.index_past_readonly_length(handle, index) {
            return false;
        }
        // A growth that would leave the dense store mostly holes (or reach an
        // index the auxiliary object may hold) stores the element sparsely.
        // Only a far write or an array with a sparse part can be one.
        if (index >= DENSE_GROW_FREE || !self.sparse_array_lengths.is_empty())
            && !non_ext
            && index < self.limits.max_array_len
            && let Some(dense) = self
                .heap
                .get(handle)
                .and_then(Cell::as_array)
                .map(|a| a.len())
            && index >= dense
            && self.dense_growth_refused(handle.to_raw(), dense, index + 1)
        {
            self.array_store_sparse(handle, dense, index, value);
            return true;
        }
        // Nothing below `index` changes: the write barrier's tail form.
        let max_len = self.limits.max_array_len;
        match self
            .get_mut_storing_from(handle, value, |c| index.min(c.ref_len()))
            .and_then(Cell::as_array_mut)
        {
            Some(a) => {
                if index >= a.len() {
                    if non_ext {
                        return false;
                    }
                    // C1: never grow the dense backing past the configured cap — a
                    // huge index (`a[4294967295] = 1`) would otherwise request a
                    // multi-gigabyte `Vec::resize` and abort the process. Refuse the
                    // grow (a no-op `false`, the same signal a frozen array returns)
                    // so the engine stays alive; callers can surface a catchable
                    // `RangeError("Invalid array length")`. `checked_add` guards the
                    // `usize` overflow at `index == usize::MAX`.
                    let Some(new_len) = index.checked_add(1) else {
                        return false;
                    };
                    if new_len > max_len {
                        return false;
                    }
                    // The skipped slots between the old end and `index` become real
                    // holes (absent indices), not `undefined` data properties.
                    let v = a.vec_mut();
                    if index == v.len() {
                        v.push(value);
                    } else {
                        v.resize(new_len, NanBox::hole());
                        v[index] = value;
                    }
                } else {
                    a[index] = value;
                }
                self.shade_stored(value);
                true
            }
            None => false,
        }
    }

    /// `arr[index] = value` for an array only the engine can reach (a
    /// combinator's state, count cell or values before they are handed out):
    /// an overwrite or an append of its dense store, with the write barrier;
    /// any other array or index takes [`set_element`](Self::set_element).
    pub(crate) fn internal_array_set(&mut self, handle: Handle, index: usize, value: NanBox) {
        if let Some(a) = self
            .get_mut_storing_from(handle, value, |c| index.min(c.ref_len()))
            .and_then(Cell::as_array_mut)
            && !a.has_side_state()
            && index <= a.len()
        {
            if index == a.len() {
                a.vec_mut().push(value);
            } else {
                a[index] = value;
            }
            self.shade_stored(value);
            return;
        }
        self.set_element(handle, index, value);
    }

    /// `arr[index] = value` into a hole of the dense store, when that `[[Set]]`
    /// is exactly the store: the array has never had side-table state (see
    /// [`crate::cell::ArrayElems`]: no index attributes or accessors, sparse
    /// length, frozen/sealed/non-extensible mark), keeps its default
    /// prototype, and no object on that chain owns an index (the memoized
    /// [`array_chain_index_free`](Self::array_chain_index_free)), so no
    /// inherited setter or read-only element can intercept the write. Whether
    /// it was done (nothing changes otherwise).
    pub fn array_fill_hole_plain(&mut self, handle: Handle, index: usize, value: NanBox) -> bool {
        let Some(Cell::Array(a)) = self.heap.get(handle) else {
            return false;
        };
        if a.has_side_state() || a.has_proto_set() || !a.get(index).is_some_and(|v| v.is_hole()) {
            return false;
        }
        if (!self.host_exotic.is_empty() && self.host_exotic.contains(&handle.to_raw()))
            || !self.array_chain_index_free(handle)
        {
            return false;
        }
        // Nothing below `index` changes: the write barrier's tail form.
        let Some(a) = self
            .get_mut_storing_from(handle, value, |c| index.min(c.ref_len()))
            .and_then(Cell::as_array_mut)
        else {
            return false;
        };
        a[index] = value;
        self.shade_stored(value);
        true
    }

    /// `O.fill(value, start, end)` over `start..end` of the array at
    /// `handle` when each `Set(O, k, value, true)` is exactly the store: the
    /// array has never had side-table state (no index attributes or
    /// accessors, sparse length, frozen/sealed/non-extensible mark) and keeps
    /// its default prototype, `end` is within its dense store, and (when the
    /// range holds a hole, whose `[[Set]]` consults the prototype chain) no
    /// object on that chain owns an index. Whether it was done (nothing
    /// changes otherwise).
    pub(crate) fn array_fill_plain(
        &mut self,
        handle: Handle,
        start: usize,
        end: usize,
        value: NanBox,
    ) -> bool {
        let Some(Cell::Array(a)) = self.heap.get(handle) else {
            return false;
        };
        if start >= end {
            // No index is written.
            return true;
        }
        if a.has_side_state() || a.has_proto_set() || end > a.len() {
            return false;
        }
        let holes = a.as_slice()[start..end].iter().any(|v| v.is_hole());
        if (!self.host_exotic.is_empty() && self.host_exotic.contains(&handle.to_raw()))
            || (holes && !self.array_chain_index_free(handle))
        {
            return false;
        }
        let Some(a) = self
            .get_mut_storing_from(handle, value, |c| start.min(c.ref_len()))
            .and_then(Cell::as_array_mut)
        else {
            return false;
        };
        a.as_mut_slice()[start..end].fill(value);
        self.shade_stored(value);
        true
    }

    /// A live Map/Set Iterator over the (non-weak) collection `coll` (`kind`
    /// 0 keys, 1 values, 2 entries), as the host's
    /// `make_live_collection_iterator` makes it, once the host has made the
    /// kind's iterator prototype (`None` before, and for any other cell).
    pub(crate) fn new_live_collection_iterator(
        &mut self,
        coll: Handle,
        kind: u8,
    ) -> Option<Handle> {
        if self.collection_is_weak(coll) {
            return None;
        }
        let proto = if self.collection_is_set(coll)? {
            self.vm_array_iter.set_iter_proto?
        } else {
            self.vm_array_iter.map_iter_proto?
        };
        let obj = self.new_object();
        self.set_object_proto(obj, Some(proto));
        self.set_hidden_property(obj, "\u{0}gcoll", NanBox::handle(coll.to_raw()));
        let state = self.collection_iter_state(coll, kind);
        self.set_hidden_property(obj, "\u{0}gcstate", NanBox::handle(state.to_raw()));
        Some(obj)
    }

    /// A live Array Iterator over the array `arr` (`kind` 0 keys, 1 values,
    /// 2 entries), as the host's `make_live_array_iterator` makes it, once
    /// the host has made `%ArrayIteratorPrototype%` (`None` before).
    pub(crate) fn new_live_array_iterator(&mut self, arr: Handle, kind: u8) -> Option<Handle> {
        let proto = self.vm_array_iter.iter_proto?;
        let obj = self.new_object();
        self.set_object_proto(obj, Some(proto));
        self.set_hidden_property(obj, "\u{0}garr", NanBox::handle(arr.to_raw()));
        self.set_hidden_property(obj, "\u{0}gkind", NanBox::number(f64::from(kind)));
        self.set_hidden_property(obj, "\u{0}gidx", NanBox::number(0.0));
        Some(obj)
    }

    /// `O.reverse()` of the array at `handle` when each `[[Get]]` / `[[Set]]`
    /// is its own data element: no side-table state (no index attributes or
    /// accessors, sparse length, frozen/sealed mark), its default prototype,
    /// and no hole (whose `HasProperty` would consult the prototype chain).
    /// Whether it was done (nothing changes otherwise). The elements only
    /// move, so the ordinary borrow's barrier (the whole object rescanned)
    /// covers it.
    pub(crate) fn array_reverse_plain(&mut self, handle: Handle) -> bool {
        let Some(Cell::Array(a)) = self.heap.get(handle) else {
            return false;
        };
        if a.has_side_state()
            || a.has_proto_set()
            || a.as_slice().iter().any(|v| v.is_hole())
            || (!self.host_exotic.is_empty() && self.host_exotic.contains(&handle.to_raw()))
        {
            return false;
        }
        if let Some(Cell::Array(a)) = self.heap.get_mut(handle) {
            a.as_mut_slice().reverse();
        }
        true
    }

    /// Whether growing the dense store of the array `raw` from `dense` to
    /// `new_len` elements is refused (see [`SparseLen`]): past
    /// [`DENSE_GROW_FREE`], a growth by more than the store's own size (which
    /// would leave it more than half holes), or one reaching the floor of the
    /// array's auxiliary-object elements. (A floor below the dense store is
    /// stale: the dense store only passes it once no such element is left.)
    fn dense_growth_refused(&self, raw: u64, dense: usize, new_len: usize) -> bool {
        new_len > dense
            && ((new_len > DENSE_GROW_FREE && new_len - dense > dense)
                || (!self.sparse_array_lengths.is_empty()
                    && self
                        .sparse_array_lengths
                        .get(&raw)
                        .is_some_and(|s| s.floor >= dense && new_len > s.floor)))
    }

    /// Stores `value` at `index` (at or past the dense store of `dense`
    /// elements) of the array at `handle` in its auxiliary object, growing the
    /// logical `length` and lowering the floor the dense store may not pass.
    fn array_store_sparse(&mut self, handle: Handle, dense: usize, index: usize, value: NanBox) {
        let key = alloc::format!("{index}");
        self.force_set_property(handle, &key, value);
        let raw = handle.to_raw();
        let s = self
            .sparse_array_lengths
            .entry(raw)
            .or_insert(SparseLen::new(dense));
        s.len = s.len.max(index + 1);
        if s.floor < dense || index < s.floor {
            s.floor = index;
        }
        self.gc_side_log.push(raw);
        self.mark_array_side_state(handle);
    }

    /// Whether the array at `handle` is non-extensible (by
    /// `preventExtensions`, `seal` or `freeze`): it cannot grow, so a `push`
    /// or `unshift` past its length must take the precise path that throws.
    #[must_use]
    pub fn array_is_non_extensible(&self, handle: Handle) -> bool {
        !self.non_extensible_arrays.is_empty()
            && self.non_extensible_arrays.contains(&handle.to_raw())
    }

    /// `arr.push(value)` — appends, returning the new length, or `None` if the
    /// cell is not an array (or the array is frozen).
    pub fn array_push(&mut self, handle: Handle, value: NanBox) -> Option<usize> {
        // A sealed / non-extensible (or frozen) array cannot grow. The registry is
        // empty for almost all arrays, so skip the `BTreeSet` probe in that case.
        if !self.non_extensible_arrays.is_empty()
            && self.non_extensible_arrays.contains(&handle.to_raw())
        {
            return None;
        }
        let max = self.limits.max_array_len;
        // (Only appends: the write barrier's tail form, if any.)
        let a = self
            .get_mut_storing_from(handle, value, Cell::ref_len)
            .and_then(Cell::as_array_mut)?;
        // C1: refuse to grow past the configured cap rather than risk an unbounded
        // allocation (a single push only adds one element, but an array already at
        // the cap must not exceed it).
        if a.len() >= max {
            return None;
        }
        a.push_back(value);
        Some(a.len())
    }

    /// `arr.push(...values)` on an array that has never had side-table state
    /// (see [`crate::cell::ArrayElems`]: no named or per-index properties,
    /// sparse length, frozen/sealed/non-extensible mark or non-writable
    /// `length`) while no prototype has an index accessor: the new length.
    /// `None`, with nothing done, for anything else (the general `push`).
    pub fn array_push_plain(&mut self, handle: Handle, values: &[NanBox]) -> Option<usize> {
        if self.proto_index_accessor_dirty {
            return None;
        }
        let max = self.limits.max_array_len;
        // (Only appends: the write barrier's tail form.)
        let a = self
            .heap
            .get_mut_append(handle, Cell::ref_len)
            .and_then(Cell::as_array_mut_plain)?;
        if a.len().saturating_add(values.len()) > max {
            return None;
        }
        // (A plain array is never a queue: queue mode marks side state.)
        a.vec_mut().extend_from_slice(values);
        Some(a.len())
    }

    /// Appends the elements `src[from..from + n]` of the array `src` to the
    /// array `dst` (as [`Self::array_push_plain`] requires it) with a single
    /// copy, where `n` is the longest run from `from` (up to `to` and the end
    /// of `src`'s dense store) that holds no hole: the number appended.
    /// `None`, with nothing done, when `dst` is not such an array, is `src`,
    /// or would pass the length cap, or (`whole`) the run is not all of
    /// `from..to`. The elements are copied straight from
    /// one store into the other (`dst`'s is taken out for the copy, which runs
    /// no code and allocates no cell).
    pub fn array_append_run_plain(
        &mut self,
        dst: Handle,
        src: Handle,
        from: usize,
        to: usize,
        whole: bool,
    ) -> Option<usize> {
        if self.proto_index_accessor_dirty || dst == src {
            return None;
        }
        let max = self.limits.max_array_len;
        let run = {
            let e = self.heap.get(src)?.as_array()?;
            let tail = e.get(from..to.min(e.len()))?;
            let run = tail.iter().position(|v| v.is_hole()).unwrap_or(tail.len());
            if whole && run < tail.len() {
                return None;
            }
            run
        };
        // (Only appends: the write barrier's tail form.)
        let a = self
            .heap
            .get_mut_append(dst, Cell::ref_len)
            .and_then(Cell::as_array_mut_plain)?;
        let old_len = a.len();
        if old_len.saturating_add(run) > max {
            return None;
        }
        let mut v = core::mem::take(a.vec_mut());
        // A little room past the run: a literal often goes on (`[...a, x]`).
        v.reserve(run + 4);
        if let Some(e) = self.heap.get(src).and_then(Cell::as_array) {
            v.extend_from_slice(&e[from..from + run]);
        }
        // The barrier above already covers everything from `old_len` on.
        if let Some(a) = self
            .heap
            .get_mut_append(dst, |_| old_len)
            .and_then(Cell::as_array_mut)
        {
            *a.vec_mut() = v;
        }
        Some(run)
    }

    /// `arr.pop()` on an array as [`Self::array_push_plain`] requires whose
    /// last element (if any) is present: the removed value.
    pub fn array_pop_plain(&mut self, handle: Handle) -> Option<NanBox> {
        if self.proto_index_accessor_dirty {
            return None;
        }
        let a = self
            .heap
            .get_mut(handle)
            .and_then(Cell::as_array_mut_plain)?;
        match a.last() {
            None => Some(NanBox::undefined()),
            Some(v) if v.is_hole() => None,
            Some(_) => a.vec_mut().pop(),
        }
    }

    /// `arr.shift()` without element moves, when that is exactly the spec's
    /// algorithm: the array's indices are plain writable data properties
    /// (no index attribute or accessor override), it is extensible with a
    /// writable `length` equal to its element count, and nothing on its
    /// prototype chain has an integer-indexed property — so a hole reads
    /// `undefined` and shifting it down just moves the hole, and no step
    /// runs user code. The removed value; `None`, with nothing done,
    /// otherwise (the general algorithm then runs). O(1) amortized for a
    /// long array (see [`crate::cell::ArrayElems::shift_front`]).
    pub fn array_shift_fast(&mut self, handle: Handle) -> Option<NanBox> {
        // A short array that never had side-table state (its `length` is its
        // dense count and writable, its elements plain data properties) and
        // holds no hole: every step reads and writes its own elements, so no
        // prototype is consulted and nothing else needs proving.
        if let Some(Cell::Array(a)) = self.heap.get(handle)
            && !a.has_side_state()
            && !a.has_proto_set()
            && a.len() <= SHIFT_SCAN_MAX
            && !a.iter().any(|v| v.is_hole())
        {
            let a = self.heap.get_mut(handle).and_then(Cell::as_array_mut)?;
            return Some(a.shift_front().unwrap_or(NanBox::undefined()));
        }
        let dense = self.heap.get(handle)?.as_array()?.len();
        if self.proto_index_accessor_dirty
            || self.array_has_index_overrides(handle)
            || self.array_is_non_extensible(handle)
            || self.array_length_is_readonly(handle)
            || self.array_length(handle) != Some(dense)
            || !self.array_chain_index_free(handle)
        {
            return None;
        }
        let a = self.heap.get_mut(handle).and_then(Cell::as_array_mut)?;
        let v = a.shift_front().unwrap_or(NanBox::undefined());
        Some(if v.is_hole() { NanBox::undefined() } else { v })
    }

    /// Whether `arr.unshift(…)` / `arr.splice(…)` on the array at `handle`
    /// is exactly a move of its dense elements, as for
    /// [`Self::array_shift_fast`]: plain writable data indices, extensible,
    /// a writable `length` equal to the element count, and an index-free
    /// prototype chain (so a hole moves as a hole, and no step runs user
    /// code or can fail). `Some(element count)` then.
    fn array_moves_plain(&mut self, handle: Handle) -> Option<usize> {
        let dense = self.heap.get(handle)?.as_array()?.len();
        if self.proto_index_accessor_dirty
            || self.array_has_index_overrides(handle)
            || self.array_is_non_extensible(handle)
            || self.array_length_is_readonly(handle)
            || self.array_length(handle) != Some(dense)
            || !self.array_chain_index_free(handle)
        {
            return None;
        }
        Some(dense)
    }

    /// `arr.unshift(...items)` as a bulk move when that is exactly the
    /// spec's algorithm (see [`Self::array_moves_plain`]), and the new length
    /// is a valid array length: the new length. O(1) amortized for a long
    /// array (see [`crate::cell::ArrayElems::unshift_front`]). `None`, with
    /// nothing done, otherwise.
    pub fn array_unshift_fast(&mut self, handle: Handle, items: &[NanBox]) -> Option<usize> {
        let len = self.array_moves_plain(handle)?;
        let new_len = len.checked_add(items.len())?;
        if new_len > self.limits.max_array_len {
            return None;
        }
        let a = self.heap.get_mut(handle).and_then(Cell::as_array_mut)?;
        a.unshift_front(items);
        for v in items {
            self.write_barrier(handle, *v);
        }
        Some(new_len)
    }

    /// The element moves of `arr.splice(start, delete, ...items)` (`start`
    /// and `delete` already clamped to the length) as one memmove when that
    /// is exactly the spec's algorithm (see [`Self::array_moves_plain`]) and
    /// the new length is a valid array length: the removed elements, holes
    /// kept. `None`, with nothing done, otherwise. The caller makes the
    /// removed array (its `ArraySpeciesCreate` must be the plain one).
    pub fn array_splice_fast(
        &mut self,
        handle: Handle,
        start: usize,
        delete: usize,
        items: &[NanBox],
    ) -> Option<Vec<NanBox>> {
        let len = self.array_moves_plain(handle)?;
        if start > len || delete > len - start {
            return None;
        }
        if len - delete + items.len() > self.limits.max_array_len {
            return None;
        }
        let a = self.heap.get_mut(handle).and_then(Cell::as_array_mut)?;
        let removed = a.splice_at(start, delete, items);
        for v in items {
            self.write_barrier(handle, *v);
        }
        Some(removed)
    }

    /// Whether no object on the array at `handle`'s prototype chain has an
    /// integer-indexed own property: its prototype is the default
    /// `%Array.prototype%`, whose own prototype is an ordinary object with
    /// none above it, and neither has an index key (data or accessor).
    /// Memoized on the two objects' key epochs, so a hit is two compares.
    pub(crate) fn array_chain_index_free(&mut self, handle: Handle) -> bool {
        let Some(Cell::Array(a)) = self.heap.get(handle) else {
            return false;
        };
        if a.has_proto_set() || self.native_protos.contains_key(&handle.to_raw()) {
            return false;
        }
        // `%Array.prototype%` is an Array exotic object: index properties are
        // its elements, or (with attributes or accessors) keys of its
        // auxiliary object, which also holds its named properties.
        let Some(ap) = self.root_array_proto else {
            return false;
        };
        let Some(Cell::Array(ap_elems)) = self.heap.get(ap) else {
            return false;
        };
        if !ap_elems.is_empty() || self.sparse_array_lengths.contains_key(&ap.to_raw()) {
            return false;
        }
        let Some(&aux) = self.aux_props.get(&ap.to_raw()) else {
            return false;
        };
        let Some(apo) = self.heap.get(aux).and_then(Cell::as_object) else {
            return false;
        };
        let Some(op) = self.object_proto(ap) else {
            return false;
        };
        let Some(opo) = self.heap.get(op).and_then(Cell::as_object) else {
            return false;
        };
        if opo.proto().is_some()
            || self.host_exotic.contains(&ap.to_raw())
            || self.host_exotic.contains(&op.to_raw())
        {
            return false;
        }
        let stamp = (aux.to_raw(), apo.key_epoch(), op.to_raw(), opo.key_epoch());
        if self.chain_index_free_memo == Some(stamp) {
            return true;
        }
        if apo.has_index_key() || opo.has_index_key() {
            return false;
        }
        self.chain_index_free_memo = Some(stamp);
        true
    }

    /// Replaces the whole contents of the array at `handle` (for in-place
    /// mutators like `splice`/`unshift`/`shift`). Returns whether it was an array.
    pub fn array_set_all(&mut self, handle: Handle, elems: Vec<NanBox>) -> bool {
        match self.heap.get_mut(handle).and_then(Cell::as_array_mut) {
            Some(a) => {
                // The sticky flags describe the array, not its elements: an
                // explicitly set `[[Prototype]]` (a subclass instance) must
                // stay visible to the fast paths that trust them, and a
                // created realm's array keeps its realm's record.
                let (side, tag) = (a.side_bits(), a.proto_tag());
                *a = elems.into();
                a.restore_side_bits(side);
                a.restore_proto_tag(tag);
                true
            }
            None => false,
        }
    }

    /// Punches a *hole* into the dense array store at `index`, growing the dense
    /// `Vec` (with holes) to `index + 1` when the index is at/beyond the current
    /// dense length — so `length` reports `index + 1`. Used by `defineProperty`
    /// when an array index becomes a user accessor (the accessor lives in the aux
    /// map; the dense slot must not shadow it with a stale data value, and the
    /// exotic `length` must still grow per ArrayDefineOwnProperty 10.4.2.1).
    /// No-op past the dense cap (the logical sparse length already covers it).
    pub fn array_index_to_hole(&mut self, handle: Handle, index: usize) {
        let cap = self.limits.max_array_len;
        let raw = handle.to_raw();
        let Some(dense) = self
            .heap
            .get(handle)
            .and_then(Cell::as_array)
            .map(|a| a.len())
        else {
            return;
        };
        if index < dense || (index < cap && !self.dense_growth_refused(raw, dense, index + 1)) {
            if let Some(a) = self.heap.get_mut(handle).and_then(Cell::as_array_mut) {
                if index < a.len() {
                    a[index] = NanBox::hole();
                } else {
                    a.vec_mut().resize(index + 1, NanBox::hole());
                }
            }
            return;
        }
        // Past the dense store's reach (beyond the cap, or a mostly-holes
        // growth): record the logical length so `array_length` reports
        // `index + 1` without materializing the slots; the accessor itself
        // lives in the auxiliary object, so the dense store must stop below it.
        let s = self
            .sparse_array_lengths
            .entry(raw)
            .or_insert(SparseLen::new(dense));
        s.len = s.len.max(index + 1);
        if index < cap && (s.floor < dense || index < s.floor) {
            s.floor = index;
        }
        self.gc_side_log.push(raw);
        self.mark_array_side_state(handle);
    }

    /// Sets an array's `length` (`arr.length = n`): truncates if smaller, pads
    /// with `undefined` if larger. Returns `false` only if not an array.
    ///
    /// A `len` within [`Limits::max_array_len`] resizes the dense backing `Vec`
    /// directly. A larger `len` (still a valid uint32, validated by the caller) is
    /// a *sparse* length: growing the dense `Vec` that far would request a
    /// multi-gigabyte allocation, so the dense storage is left untouched and the
    /// spec-visible `length` is recorded as a logical override (see
    /// [`array_length`](Realm::array_length)). This makes `arr.length = 4294967295`
    /// on an empty array report `4294967295` without materializing 4 billion holes.
    ///
    /// [`Limits::max_array_len`]: crate::limits::Limits::max_array_len
    pub fn set_array_length(&mut self, handle: Handle, len: usize) -> bool {
        let cap = self.limits.max_array_len;
        let raw = handle.to_raw();
        // The prior logical length, to detect a shrink that must delete sparse
        // elements (integer-index named properties stored past the dense cap).
        let old_len = self.array_length(handle);
        let dense = self
            .heap
            .get(handle)
            .and_then(Cell::as_array)
            .map_or(0, |a| a.len());
        // Sparse past the cap, or when the dense store would be mostly holes
        // (see `SparseLen`).
        let sparse = len > cap || self.dense_growth_refused(raw, dense, len);
        let is_array = match self.heap.get_mut(handle).and_then(Cell::as_array_mut) {
            Some(a) => {
                if sparse {
                    // Keep whatever dense elements exist and record the logical
                    // length (here `len > a.len()`), keeping the floor of the
                    // auxiliary-object elements.
                    let s = self
                        .sparse_array_lengths
                        .entry(raw)
                        .or_insert(SparseLen::new(len));
                    s.len = len;
                    // A lowering sweeps every auxiliary element at or past
                    // `len`, so none is left at or past the floor.
                    if len <= s.floor {
                        s.floor = usize::MAX;
                    }
                    self.gc_side_log.push(raw);
                } else {
                    // Within the dense cap: resize for real and drop any prior sparse
                    // override (the dense length is now authoritative). Slots added
                    // past the old end are *holes* (absent indices), not `undefined`
                    // data properties — `new Array(10)` and `arr.length = 10` create
                    // a sparse array whose indices report `HasProperty === false`.
                    a.vec_mut().resize(len, NanBox::hole());
                    self.sparse_array_lengths.remove(&raw);
                }
                true
            }
            None => false,
        };
        if !is_array {
            return false;
        }
        if sparse {
            self.mark_array_side_state(handle);
        }
        // On a shrink, delete every *sparse* element (an integer-index named
        // property stored past the dense cap) whose index is >= the new length.
        // The dense `Vec` resize above already dropped in-dense indices; the aux
        // object it cannot reach is swept here so `arr[hugeIdx]` reads `undefined`
        // after `arr.length` is lowered below it (ArraySetLength deletes them).
        if old_len.is_some_and(|old| len < old)
            && let Some(aux) = self.aux_props.get(&raw).copied()
        {
            // The marked keys too: an element the dense store holds keeps its
            // attribute override (non-writable, non-enumerable) as a mark on its
            // key alone, which must go with the element, or the index re-created
            // by a later `length` growth would inherit it.
            let mut doomed: Vec<alloc::string::String> = self
                .heap
                .get(aux)
                .and_then(Cell::as_object)
                .map(|o| {
                    let mut keys = o.all_keys();
                    keys.extend(o.marked_keys());
                    keys.iter()
                        .filter(|k| {
                            // Only *array index* properties (0 <= i < 2**32-1) are
                            // swept by ArraySetLength. `"4294967295"` (2**32-1) and
                            // `"4294967296"` are ordinary named properties that a
                            // `length` shrink must leave untouched.
                            k.parse::<usize>().is_ok_and(|i| {
                                i >= len
                                    && (i as u64) < u64::from(u32::MAX)
                                    && alloc::format!("{i}") == **k
                            })
                        })
                        .map(|s| alloc::string::String::from(*s))
                        .collect()
                })
                .unwrap_or_default();
            doomed.sort_unstable();
            doomed.dedup();
            if !doomed.is_empty() {
                let root = Rc::clone(&self.root_shape);
                if let Some(o) = self.heap.get_mut(aux).and_then(Cell::as_object_mut) {
                    for k in &doomed {
                        o.delete(Rc::clone(&root), k);
                    }
                }
            }
        }
        true
    }

    /// Whether an `arr.length = new_len` set needs the interpreter's
    /// descriptor-aware ArraySetLength rather than the VM's plain
    /// `set_array_length`. True when the array's `length`
    /// is non-writable (the set must be rejected / strict-thrown), or when a shrink
    /// could hit a non-configurable index (ArraySetLength's stop-and-fail). Returns
    /// `false` for the common unrestricted array, so the VM keeps its fast path.
    #[must_use]
    pub fn array_length_set_needs_slow_path(&self, handle: Handle, new_len: usize) -> bool {
        let raw = handle.to_raw();
        if self.array_length_is_readonly(handle) {
            return true;
        }
        // Only a shrink can hit a non-configurable index.
        let cur = self.array_length(handle).unwrap_or(0);
        if new_len >= cur {
            return false;
        }
        self.frozen_arrays.contains(&raw)
            || self.sealed_arrays.contains(&raw)
            || self
                .aux_props
                .get(&raw)
                .and_then(|a| self.heap.get(*a))
                .and_then(Cell::as_object)
                .is_some_and(|o| !o.non_configurable_is_empty())
    }

    /// `ArraySetLength` (ECMA-262 10.4.3.1) shrink semantics: lower the array's
    /// `length` to `new_len`, deleting elements from the top down. A to-be-deleted
    /// index that is **non-configurable** (a frozen/sealed array, or one demoted via
    /// `defineProperty(arr, i, {configurable:false})`) cannot be removed — deletion
    /// stops there, the length is left at `that_index + 1`, and `Ok(false)` is
    /// returned (a throwing context surfaces a TypeError). When every deletion
    /// down to `new_len` succeeds, the length becomes `new_len` and `Ok(true)` is
    /// returned. A non-shrinking `new_len` (>= current length) just sets the length.
    ///
    /// Returns `false` (the bool) only on the stop-at-non-configurable case; the
    /// outer `bool` of the tuple is whether `handle` was an array at all.
    #[must_use]
    pub fn array_set_length_truncating(&mut self, handle: Handle, new_len: usize) -> (bool, bool) {
        let cur = match self.array_length(handle) {
            Some(n) => n,
            None => return (false, false),
        };
        if new_len >= cur {
            return (true, self.set_array_length(handle, new_len));
        }
        // Find the highest present, non-configurable index in [new_len, cur). The
        // common case (no per-index flags, not frozen/sealed) has none, so the
        // override probe short-circuits and the truncation is a plain resize.
        let raw = handle.to_raw();
        let restricted = self.frozen_arrays.contains(&raw)
            || self.sealed_arrays.contains(&raw)
            || self
                .aux_props
                .get(&raw)
                .and_then(|a| self.heap.get(*a))
                .and_then(Cell::as_object)
                .is_some_and(|o| !o.non_configurable_is_empty());
        let mut stop_at: Option<usize> = None;
        if restricted {
            // Only an index that actually *exists* can halt the deletion, and an
            // index exists either in the dense `Vec` or as an integer-keyed own
            // property on the aux object. Scanning the whole `[new_len, cur)`
            // range would walk the *logical* length — up to 2^32-1 for a sparse
            // array (`arr.length = 2**32 - 1; arr.length = 2`), which never
            // finishes. Bound the dense walk by the dense length and find any
            // out-of-dense stopper by looking at the aux keys directly.
            let dense_len = self
                .heap
                .get(handle)
                .and_then(Cell::as_array)
                .map_or(0, |a| a.len());
            let mut i = cur.min(dense_len);
            while i > new_len {
                i -= 1;
                let key = alloc::format!("{i}");
                let present =
                    !self.array_hole_at(handle, i) || self.accessor(handle, &key).is_some();
                if present && self.property_is_non_configurable(handle, &key) {
                    stop_at = Some(i);
                    break;
                }
            }
            // Sparse (past-the-dense-cap) indices: the highest non-configurable
            // one in range wins over any dense stopper below it.
            if let Some(aux) = self.aux_props.get(&raw).copied()
                && let Some(o) = self.heap.get(aux).and_then(Cell::as_object)
            {
                let sparse_stop = o
                    .all_keys()
                    .into_iter()
                    .filter_map(|k| k.parse::<usize>().ok().map(|i| (i, k)))
                    .filter(|&(i, _)| i >= new_len && i < cur && i >= dense_len)
                    .filter(|(_, k)| o.is_non_configurable(k))
                    .map(|(i, _)| i)
                    .max();
                if let Some(i) = sparse_stop
                    && stop_at.is_none_or(|s| i > s)
                {
                    stop_at = Some(i);
                }
            }
        }
        match stop_at {
            // Deletion halted at `i`: keep everything up to and including it.
            Some(i) => {
                self.set_array_length(handle, i + 1);
                (false, true)
            }
            None => (true, self.set_array_length(handle, new_len)),
        }
    }

    /// `arr.pop()` — removes and returns the last element (`undefined` if empty
    /// or not an array).
    pub fn array_pop(&mut self, handle: Handle) -> NanBox {
        let v = self
            .heap
            .get_mut(handle)
            .and_then(Cell::as_array_mut)
            .and_then(crate::cell::ArrayElems::pop_back)
            .unwrap_or(NanBox::undefined());
        // A popped hole reads as `undefined` (the sentinel never escapes).
        if v.is_hole() { NanBox::undefined() } else { v }
    }

    /// The `typeof` string for the heap value at `handle` (`"string"`/`"object"`),
    /// or `None` if the handle is stale.
    #[must_use]
    pub fn type_of(&self, handle: Handle) -> Option<&'static str> {
        Some(self.heap.get(handle)?.type_of())
    }

    /// The value of own property `key` on the object at `handle`, or `None` if
    /// the property is absent, the cell is not an object, or the handle is stale.
    #[must_use]
    pub fn get_property(&self, handle: Handle, key: &str) -> Option<NanBox> {
        if let Some(o) = self.heap.get(handle)?.as_object() {
            return o.get(key);
        }
        if let Some(v) = self.vm_fn_meta_value(handle, key) {
            return Some(v);
        }
        // A non-object cell (array/function): look in its auxiliary props.
        match self.aux_props.get(&handle.to_raw()) {
            Some(aux) => self.heap.get(*aux)?.as_object()?.get(key),
            None => self.owed_property(handle, key),
        }
    }

    /// [`get_property`](Self::get_property) of an owing VM closure (see
    /// [`defer_vm_fn_prototype`](Self::defer_vm_fn_prototype)): its marker
    /// is `true`; its `prototype` is read only once materialized.
    #[cold]
    fn owed_property(&self, handle: Handle, key: &str) -> Option<NanBox> {
        if !self.fn_owes_proto(handle) {
            return None;
        }
        debug_assert!(
            key != "prototype",
            "the `prototype` of an owing closure read before materializing it"
        );
        self.owed_fn_props.as_ref()?.get(key)
    }

    /// A validated hit of the site's prototype-chain cache for `key` on the
    /// object at `handle` (see [`crate::ic::ChainCache`] for why a hit is
    /// exact): the data value, or the holder's accessor pair and whether the
    /// holder is the receiver itself. `None` is a miss (take the slow path).
    #[must_use]
    pub fn chain_cached_get(
        &self,
        handle: Handle,
        key: &str,
        cache: &crate::ic::PropertyCache,
    ) -> Option<ChainHit> {
        let mut entry = cache.chain.as_deref();
        while let Some(chain) = entry {
            if let Some(hit) = self.chain_entry_get(handle, key, chain) {
                return Some(hit);
            }
            entry = chain.alt.as_deref();
        }
        None
    }

    /// [`chain_cached_get`](Self::chain_cached_get) of one entry of the
    /// site's list.
    fn chain_entry_get(
        &self,
        handle: Handle,
        key: &str,
        chain: &crate::ic::ChainCache,
    ) -> Option<ChainHit> {
        let last = chain.shapes.len().checked_sub(1)?;
        if chain.absent {
            // Every object still lacks the key and the chain still ends here.
            let mut cur = handle;
            for (i, shape) in chain.shapes.iter().enumerate() {
                let Some(Cell::Object(o)) = self.heap.get(cur) else {
                    return None;
                };
                if !o.shaped_shape().is_some_and(|s| Rc::ptr_eq(s, shape))
                    || self.is_host_exotic(cur)
                    || (!o.has_no_accessors() && o.accessor(key).is_some())
                {
                    return None;
                }
                match o.proto() {
                    Some(p) if i < last => cur = p,
                    None if i == last => return Some(ChainHit::Absent),
                    _ => return None,
                }
            }
            return None;
        }
        let mut cur = handle;
        for (i, shape) in chain.shapes.iter().enumerate() {
            let Some(Cell::Object(o)) = self.heap.get(cur) else {
                return None;
            };
            if !o.shaped_shape().is_some_and(|s| Rc::ptr_eq(s, shape)) || self.is_host_exotic(cur) {
                return None;
            }
            let acc = if o.has_no_accessors() {
                None
            } else {
                o.accessor(key)
            };
            if i == last {
                return if chain.accessor {
                    acc.map(|(g, s)| ChainHit::Accessor(g, s, i == 0))
                } else if acc.is_some() {
                    None
                } else {
                    o.slot(chain.slot).map(ChainHit::Data)
                };
            }
            if acc.is_some() {
                return None;
            }
            cur = o.proto()?;
        }
        None
    }

    /// Arms the site's prototype-chain cache for `key` from the object at
    /// `handle`: walks the chain while every object is an ordinary shaped,
    /// non-host-exotic object (at most [`CHAIN_FILL_DEPTH`] deep) and records
    /// the shapes up to the first one that has `key` as an accessor or a data
    /// property. Leaves the cache unarmed when the walk meets anything else or
    /// finds nothing.
    pub fn chain_cache_fill(
        &self,
        handle: Handle,
        key: &str,
        cache: &mut crate::ic::PropertyCache,
    ) {
        if cache.chain_fills >= crate::ic::CHAIN_FILL_LIMIT {
            cache.chain = None;
            return;
        }
        cache.chain_fills += 1;
        let old = cache.chain.take();
        let mut shapes = Vec::new();
        let mut cur = handle;
        for _ in 0..CHAIN_FILL_DEPTH {
            let Some(Cell::Object(o)) = self.heap.get(cur) else {
                return;
            };
            let Some(shape) = o.shaped_shape() else {
                return;
            };
            // A primitive wrapper (its shape has the `\0prim` slot) may own
            // synthesized String-exotic properties that no slot records, so it
            // is never cached; every object sharing a cached shape is then
            // not one either.
            if self.is_host_exotic(cur) || shape.is_wrapper() {
                return;
            }
            shapes.push(Rc::clone(shape));
            let (slot, accessor) = if o.accessor(key).is_some() {
                (0, true)
            } else if let Some(slot) = shape.lookup(key) {
                (slot, false)
            } else {
                match o.proto() {
                    Some(p) => {
                        cur = p;
                        continue;
                    }
                    None => {
                        cache.chain = Some(alloc::boxed::Box::new(crate::ic::ChainCache {
                            shapes,
                            slot: 0,
                            accessor: false,
                            absent: true,
                            fn_links: None,
                            alt: crate::ic::ChainCache::keep_tail(old),
                        }));
                        return;
                    }
                }
            };
            cache.chain = Some(alloc::boxed::Box::new(crate::ic::ChainCache {
                shapes,
                slot,
                accessor,
                absent: false,
                fn_links: None,
                alt: crate::ic::ChainCache::keep_tail(old),
            }));
            return;
        }
    }

    /// The ordinary `[[Get]]` lookup of `key` from the object at `handle`,
    /// answered only while every object on the chain is one whose `[[Get]]` is
    /// exactly OrdinaryGet over its own data slots and accessors: a shaped or
    /// dictionary [`Cell::Object`] that is neither host-exotic nor a primitive
    /// wrapper (the same objects the VM's prototype-chain cache accepts). On
    /// such a chain the result is the first object's accessor for `key`, else
    /// its data property, else (past the end) absence. `None` means the walk met
    /// anything else (or ran unusually deep): take the general path. The
    /// receiver itself may also be a RegExp, or an Array for a key that is
    /// neither `length` nor numeric-looking: their own properties are then
    /// those of their auxiliary object (plus a RegExp's `lastIndex`).
    ///
    /// The `bool` of a hit says whether the receiver itself holds it.
    #[must_use]
    pub fn ordinary_chain_get(&self, handle: Handle, key: &str) -> Option<(ChainHit, bool)> {
        self.chain_get_inner(handle, key, false)
    }

    /// [`ordinary_chain_get`](Self::ordinary_chain_get) for the lookup of a
    /// method on a *primitive*, starting at its prototype intrinsic
    /// ([`primitive_proto`](Self::primitive_proto)): `%String.prototype%`,
    /// `%Number.prototype%` and `%Boolean.prototype%` are themselves primitive
    /// wrappers, whose exotic own properties (a String's `length` and indices)
    /// are never a named key, so for one the walk reads them as ordinary.
    #[must_use]
    pub fn primitive_chain_get(&self, start: Handle, key: &str) -> Option<ChainHit> {
        self.chain_get_inner(start, key, true).map(|(hit, _)| hit)
    }

    fn chain_get_inner(
        &self,
        handle: Handle,
        key: &str,
        wrappers_ok: bool,
    ) -> Option<(ChainHit, bool)> {
        let named = key != "length" && !key.as_bytes().first().is_some_and(u8::is_ascii_digit);
        let mut cur = handle;
        for depth in 0..64 {
            let own = depth == 0;
            if self.is_host_exotic(cur) {
                return None;
            }
            match self.heap.get(cur)? {
                Cell::Object(o) => {
                    if o.is_prim_wrapper() && !(wrappers_ok && named) {
                        return None;
                    }
                    if !o.has_no_accessors()
                        && let Some((g, s)) = o.accessor(key)
                    {
                        return Some((ChainHit::Accessor(g, s, own), own));
                    }
                    if let Some(v) = o.get(key) {
                        return Some((ChainHit::Data(v), own));
                    }
                    match o.proto() {
                        Some(p) => cur = p,
                        None => return Some((ChainHit::Absent, false)),
                    }
                }
                // A RegExp's or an Array's own *named* properties are those of
                // its auxiliary object (a receiver RegExp's `lastIndex` aside;
                // an Array's `length` and indices are left to the general
                // path), and its `[[Prototype]]` is `object_proto`'s.
                cell @ (Cell::RegExp { .. } | Cell::Array(_)) => {
                    if matches!(cell, Cell::Array(_)) && !named {
                        return None;
                    }
                    if let Some(aux) = self.aux_props.get(&cur.to_raw()) {
                        let o = self.heap.get(*aux)?.as_object()?;
                        if let Some((g, s)) = o.accessor(key) {
                            return Some((ChainHit::Accessor(g, s, own), own));
                        }
                        if let Some(v) = o.get(key) {
                            return Some((ChainHit::Data(v), own));
                        }
                    }
                    // `lastIndex` is an own data property of every RegExp, kept
                    // in the cell unless a definition moved it to the auxiliary
                    // object. (Only the receiver's: deeper in the chain the
                    // general path reads the auxiliary slot alone.)
                    if let Cell::RegExp { last_index, .. } = cell
                        && key == "lastIndex"
                    {
                        if !own {
                            return None;
                        }
                        return Some((ChainHit::Data(NanBox::number(*last_index as f64)), true));
                    }
                    cur = self.object_proto(cur)?;
                }
                // A host function's own named properties (a constructor's
                // statics: `Buffer.from`) are those of its auxiliary object,
                // and its `[[Prototype]]` is `object_proto`'s. Its `name` and
                // `length`, which its registry entry may supply, are left to
                // the general path.
                Cell::HostFn(_) => {
                    if !named || key == "name" {
                        return None;
                    }
                    if let Some(aux) = self.aux_props.get(&cur.to_raw()) {
                        let o = self.heap.get(*aux)?.as_object()?;
                        if let Some((g, s)) = o.accessor(key) {
                            return Some((ChainHit::Accessor(g, s, own), own));
                        }
                        if let Some(v) = o.get(key) {
                            return Some((ChainHit::Data(v), own));
                        }
                    }
                    cur = self.object_proto(cur)?;
                }
                _ => return None,
            }
        }
        None
    }

    /// The `length` of the [`Cell::Array`] at `handle` (see
    /// [`array_length`](Realm::array_length)); `None` for any other cell.
    #[inline]
    #[must_use]
    pub fn plain_array_length(&self, handle: Handle) -> Option<usize> {
        match self.heap.get(handle)? {
            Cell::Array(_) => self.array_length(handle),
            _ => None,
        }
    }

    /// Whether the cell at `handle` is an ordinary object ([`Cell::Object`]).
    #[inline]
    #[must_use]
    pub fn is_object_cell(&self, handle: Handle) -> bool {
        matches!(self.heap.get(handle), Some(Cell::Object(_)))
    }

    /// Whether a new data property may be added to the object at `handle` the
    /// ordinary way: a shaped, extensible (so neither sealed nor frozen)
    /// [`Cell::Object`].
    #[inline]
    #[must_use]
    pub fn object_accepts_new_property(&self, handle: Handle) -> bool {
        matches!(self.heap.get(handle), Some(Cell::Object(o))
            if o.is_extensible() && !o.is_frozen() && !o.is_sealed() && o.shaped_shape().is_some())
    }

    /// Whether `handle` is an ordinary object ([`Cell::Object`]) with no own
    /// accessor property named `key` (most objects have no accessors at all,
    /// making this a constant-time test). `false` for any other cell.
    #[inline]
    #[must_use]
    pub fn object_lacks_own_accessor(&self, handle: Handle, key: &str) -> bool {
        matches!(self.heap.get(handle), Some(Cell::Object(o)) if o.accessor(key).is_none())
    }

    /// Element `n` of a plain dense array when nothing can intercept the read:
    /// a present (non-hole) element of a `Cell::Array` with no aux object (so no
    /// per-index accessor or attribute override, and not a mapped `arguments`)
    /// that is not host-exotic. `None` sends the read down the full path.
    #[inline]
    #[must_use]
    pub fn plain_array_get(&self, handle: Handle, n: f64) -> Option<NanBox> {
        let Some(Cell::Array(a)) = self.heap.get(handle) else {
            return None;
        };
        // (An array index is below 2**32 − 1; `!(..)` also refuses NaN.)
        if !(0.0..4_294_967_295.0).contains(&n) {
            return None;
        }
        let i = n as u32;
        if f64::from(i) != n {
            return None;
        }
        let v = *a.get(i as usize)?;
        // Named own properties (a match result's `index`/`input`/`groups`)
        // live in an aux object and cannot shadow a present dense element (an
        // index accessor sits over a hole). Only the two internal markers that
        // make a cell's indices the host's (a boxed String primitive, a mapped
        // arguments object) send the read to the slow path, and the array's
        // side bits record whether its aux object may hold one
        // (`note_aux_key`): no look at that object.
        if v.is_hole() || a.has_host_indices() || self.is_host_exotic(handle) {
            return None;
        }
        debug_assert!(
            !self.aux_holds_index_marker(handle),
            "an index marker the array's side bits miss"
        );
        Some(v)
    }

    /// Whether the auxiliary object of `handle` holds one of the internal
    /// markers that make a cell's indices the host's (the slow check the
    /// side bit [`crate::cell::ARRAY_SIDE_HOST_INDICES`] stands for).
    fn aux_holds_index_marker(&self, handle: Handle) -> bool {
        self.aux_props.get(&handle.to_raw()).is_some_and(|aux| {
            self.heap
                .get(*aux)
                .and_then(Cell::as_object)
                .is_none_or(|o| {
                    o.get(crate::shape::PRIM_WRAP_KEY).is_some() || o.get(ARGS_CELLS).is_some()
                })
        })
    }

    /// Notes that `key` is being given to the auxiliary object of the cell
    /// at `handle`: for an array and one of the internal markers that make a
    /// cell's indices the host's (`\0prim`, `\0argsmapped`), its side bit
    /// [`crate::cell::ARRAY_SIDE_HOST_INDICES`], which the element fast
    /// paths test instead of looking the markers up. Every path that adds a
    /// key to an array's auxiliary object calls it (a String key cannot
    /// spell an internal one: those are only the engine's own).
    #[inline]
    fn note_aux_key(&mut self, handle: Handle, key: &str) {
        if key.as_bytes().first() == Some(&0) {
            self.note_aux_marker(handle, key);
        }
    }

    /// [`note_aux_key`](Self::note_aux_key) of an internal key.
    #[inline(never)]
    fn note_aux_marker(&mut self, handle: Handle, key: &str) {
        if (key == crate::shape::PRIM_WRAP_KEY || key == ARGS_CELLS)
            && let Some(Cell::Array(a)) = self.heap.get_mut(handle)
        {
            a.mark_host_indices();
        }
    }

    /// Recomputes the array at `handle`'s
    /// [`crate::cell::ARRAY_SIDE_HOST_INDICES`] bit from its auxiliary
    /// object, for a path that filled that object by other means than the
    /// realm's property writers (a snapshot restore).
    pub(crate) fn refresh_array_host_indices(&mut self, handle: Handle) {
        if self.aux_holds_index_marker(handle)
            && let Some(Cell::Array(a)) = self.heap.get_mut(handle)
        {
            a.mark_host_indices();
        }
    }

    /// The inline-cache fast path for a plain object's `GetProp`: reads own data
    /// property `key` on the object at `handle`, consulting `cache` so a repeat
    /// access on the same shape skips the name lookup (a shape-pointer compare
    /// plus a slot load).
    ///
    /// Returns `None` — signalling the bytecode VM to take its slow path — when
    /// the cell at `handle` is *not* a plain shaped object (arrays, functions,
    /// strings, etc. carry no shape), or when the property is absent. A
    /// dictionary-mode object reads correctly through this method but never binds
    /// the cache (its sentinel shape resolves no key); see
    /// [`Object::cached_get`]. Accessors and special keys are the VM's
    /// responsibility and are filtered out before this is reached.
    pub fn object_cached_get(
        &self,
        handle: Handle,
        key: &str,
        cache: &mut crate::ic::PropertyCache,
    ) -> Option<NanBox> {
        self.heap.get(handle)?.as_object()?.cached_get(key, cache)
    }

    /// The object heap's slot-array base pointer + length, for the generic-JIT
    /// inline property-get fast path (`jit_arena` helper). Re-read on every
    /// fast-path entry so a reallocated arena is always addressed at its current
    /// base; the length is the raw slot count (the handle-index bound).
    /// The heap's `extra`-part pool's data pointer and length, for the
    /// layout test.
    #[cfg(all(test, feature = "jit", jit_native))]
    pub(crate) fn jit_extra_pool_raw(&self) -> (usize, usize) {
        self.heap.extra_pool_raw()
    }

    /// The heap's rare-part pool's data pointer and length, for the layout
    /// test.
    #[cfg(all(test, feature = "jit", jit_native))]
    pub(crate) fn jit_rare_pool_raw(&self) -> (usize, usize) {
        self.heap.rare_pool_raw()
    }

    #[cfg(all(feature = "jit", jit_native))]
    #[must_use]
    pub(crate) fn jit_arena_slots(&self) -> (*const u8, usize) {
        self.heap.slots_raw()
    }

    /// Whether the spec `.length` of the array at `handle` equals its dense
    /// element-`Vec` length — so the generic-JIT inline `.length` fast path may read
    /// that length raw (see `nbvm::jit_array_len_dense`). True iff `handle` is a
    /// [`Cell::Array`] (VM functions are [`Cell::VmFunction`], so never one) that
    /// carries **no** aux object (conservatively excluding any array with named
    /// props) and has **no** sparse logical-length override (`arr.length` set
    /// beyond the dense cap). A leaf, non-allocating read. `false` for any
    /// non-array. The sparse-length probe is skipped while no array has one (the
    /// common case), so a hot `arr[i]`/`arr.length` pays one heap lookup plus an
    /// O(1) aux miss.
    #[cfg(all(feature = "jit", jit_native))]
    #[must_use]
    pub(crate) fn jit_array_len_is_dense(&self, handle: Handle) -> bool {
        let raw = handle.to_raw();
        self.heap.get(handle).and_then(Cell::as_array).is_some()
            && !self.aux_props.contains_key(&raw)
            && (self.sparse_array_lengths.is_empty()
                || !self.sparse_array_lengths.contains_key(&raw))
    }

    /// For the generic-JIT inline property fast paths: `Some(qualifies)` when
    /// `handle` is an ordinary [`Cell::Object`] (one heap lookup), `None` for any
    /// other cell (the caller then applies its general test). An ordinary object
    /// cell is never a string, proxy, typed array or host function, so it needs
    /// the host's `[[Get]]` only if it is host-exotic; a property *store* (`set`)
    /// additionally refuses a String wrapper (own `\0prim`), whose index and
    /// `length` keys are exotic.
    #[cfg(all(feature = "jit", jit_native))]
    #[must_use]
    pub(crate) fn jit_plain_object(&self, handle: Handle, set: bool) -> Option<bool> {
        let Some(Cell::Object(o)) = self.heap.get(handle) else {
            return None;
        };
        Some(!self.is_host_exotic(handle) && !(set && o.is_prim_wrapper()))
    }

    /// Whether `handle` is a plain dense array on which the generic-JIT inline
    /// element-SET fast path may store in place at any in-bounds index — i.e. it is
    /// a [`Cell::Array`] that is **not** frozen/sealed, carries **no** per-index
    /// override aux object (which could demote an index to an accessor /
    /// non-writable / hidden property), and whose dense length is within
    /// `max_array_len` (so an in-bounds index can never trip the refuse-past-cap
    /// `RangeError`). This is exactly the negation of what
    /// [`array_index_has_override`](Realm::array_index_has_override) consults plus
    /// the length bound, evaluated once per store (a leaf, non-allocating read, so
    /// it never reallocates the arena). Returns `false` for any non-array receiver.
    #[cfg(all(feature = "jit", jit_native))]
    #[must_use]
    pub(crate) fn jit_array_unrestricted(&self, handle: Handle) -> bool {
        let raw = handle.to_raw();
        let Some(a) = self.heap.get(handle).and_then(Cell::as_array) else {
            return false;
        };
        // The integrity sets are empty in most programs: skip their probes then.
        (self.frozen_arrays.is_empty() || !self.frozen_arrays.contains(&raw))
            && (self.sealed_arrays.is_empty() || !self.sealed_arrays.contains(&raw))
            && !self.aux_props.contains_key(&raw)
            && a.len() <= self.limits.max_array_len
    }

    /// The inline-cache fast path for a plain object's `SetProp`: writes `value`
    /// to an *existing* own data property `key` on the object at `handle`,
    /// consulting `cache`, and reports whether the in-place write happened.
    ///
    /// Returns `false` — signalling the bytecode VM to take its slow path — when
    /// the cell is not a plain shaped object, when `key` is not already an own
    /// data property (a new property is a shape transition, handled by
    /// [`set_property`](Realm::set_property)), when the object is in dictionary
    /// mode, or when the property is frozen/read-only. On a `true` result the
    /// write barrier is applied, matching the slow path.
    pub fn object_cached_set(
        &mut self,
        handle: Handle,
        key: &str,
        value: NanBox,
        cache: &mut crate::ic::PropertyCache,
    ) -> bool {
        let wrote = self
            .heap
            .get_mut(handle)
            .and_then(Cell::as_object_mut)
            .is_some_and(|o| o.cached_set(key, value, cache));
        if wrote {
            self.write_barrier(handle, value);
        }
        wrote
    }

    /// Tags the object at `handle` with the class it was constructed from.
    pub fn set_class_tag(&mut self, handle: Handle, class_id: u32) {
        if let Some(o) = self.heap.get_mut(handle).and_then(Cell::as_object_mut) {
            o.set_class_tag(class_id);
        } else {
            // A non-object cell (a derived native instance: a real Map/Set/typed
            // array/… created by `class S extends Map {}`) keeps its class tag in a
            // side table, so `instanceof Subclass` still walks the class chain.
            self.native_class_tags.insert(handle.to_raw(), class_id);
            self.gc_side_log.push(handle.to_raw());
        }
    }

    /// The class tag of the cell at `handle`, if any — the inline tag for a plain
    /// object, else the side-table tag for a derived native instance.
    #[must_use]
    pub fn class_tag(&self, handle: Handle) -> Option<u32> {
        if let Some(o) = self.heap.get(handle).and_then(Cell::as_object) {
            return o.class_tag();
        }
        self.native_class_tags.get(&handle.to_raw()).copied()
    }

    /// Deletes own property `key` from the object at `handle`; returns whether
    /// anything was removed.
    pub fn delete_property(&mut self, handle: Handle, key: &str) -> bool {
        let root = Rc::clone(&self.root_shape);
        // An array's `length` is non-configurable: `delete arr.length` always fails.
        if key == "length" && self.heap.get(handle).and_then(Cell::as_array).is_some() {
            return false;
        }
        // A String exotic object (`new String("…")` wrapper) has non-configurable
        // synthesized own properties: `length` and each integer index in
        // `[0, length)`. `[[Delete]]` on them returns false. (`string_object_len`
        // reads the boxed `[[StringData]]` via `PRIM_WRAP`; it is `None` for an
        // ordinary object, so this never affects a normal `delete`.)
        if self.heap.get(handle).and_then(Cell::as_object).is_some()
            && let Some(len) = self.string_object_len(handle)
        {
            if key == "length" {
                return false;
            }
            if let Ok(i) = key.parse::<usize>()
                && crate::realm::is_canonical_decimal(key)
                && i < len
            {
                return false;
            }
        }
        // A **primitive string** cell has the same String-exotic own properties as
        // the wrapper above: a non-configurable `length` and a non-configurable
        // index for every code unit. `delete "foo".length` / `delete "foo"[0]`
        // therefore return false (and throw in strict code).
        if let Some(len) = self.string_utf16_len(handle) {
            if key == "length" {
                return false;
            }
            if let Ok(i) = key.parse::<usize>()
                && crate::realm::is_canonical_decimal(key)
                && i < len
            {
                return false;
            }
        }
        // A RegExp's `lastIndex` is defined by RegExpAlloc as
        // `{ writable: true, enumerable: false, configurable: false }`, so it can
        // never be deleted.
        if key == "lastIndex" && matches!(self.heap.get(handle), Some(Cell::RegExp { .. })) {
            return false;
        }
        // An array index is an element of the dense store (or a hole carrying an aux
        // accessor), not a named slot — `delete arr[i]` must punch a hole there, not
        // merely touch the aux object.
        if self.heap.get(handle).and_then(Cell::as_array).is_some()
            && key != "length"
            && let Ok(i) = key.parse::<usize>()
            && crate::realm::is_canonical_decimal(key)
        {
            {
                // A present element, or an accessor installed over a hole, is the own
                // property to delete. Anything else (out of range, an already-absent
                // hole) is a no-op that still "succeeds".
                let present = !self.array_hole_at(handle, i)
                    && self
                        .heap
                        .get(handle)
                        .and_then(Cell::as_array)
                        .is_some_and(|a| i < a.len());
                let has_accessor = self.accessor(handle, key).is_some();
                // An element stored past the dense cap lives in the aux object.
                let in_aux = self.aux_obj(handle).is_some_and(|o| o.has_own_key(key));
                if !present && !has_accessor && !in_aux {
                    return true;
                }
                // A non-configurable index (frozen array, or one demoted via
                // `defineProperty`) cannot be deleted.
                if self.property_is_non_configurable(handle, key) {
                    return false;
                }
                // Punch a hole in the dense store and clear every aux entry for the
                // index (accessor + attribute flags), so a later re-add starts fresh.
                if let Some(a) = self.heap.get_mut(handle).and_then(Cell::as_array_mut)
                    && i < a.len()
                {
                    a[i] = NanBox::hole();
                }
                if let Some(aux) = self.aux_for_write(handle)
                    && let Some(o) = self.heap.get_mut(aux).and_then(Cell::as_object_mut)
                {
                    o.delete(root, key);
                }
                return true;
            }
            // A non-index named property on an array falls through to the aux path.
        }
        if self.heap.get(handle).and_then(Cell::as_object).is_some() {
            let o = self
                .heap
                .get_mut(handle)
                .and_then(Cell::as_object_mut)
                .expect("object cell");
            // Deleting a non-configurable property (a sealed/frozen object, or
            // one marked `configurable: false`) fails — but only if it exists;
            // deleting a missing property is a no-op that still "succeeds".
            if (o.is_sealed() || o.is_non_configurable(key)) && o.has_own_key(key) {
                return false;
            }
            // A bound function (an ordinary object cell with the reserved
            // `\0bnd_t` slot) has its `name`/`length` synthesized on read
            // when the physical slot is absent: record the deletion, as for
            // the callables below, so they do not come back.
            let tomb = fn_meta_tombstone(key).filter(|_| o.has_own_key("\u{0}bnd_t"));
            o.delete(root, key);
            if let Some(tomb) = tomb {
                self.set_hidden_property(handle, tomb, NanBox::boolean(true));
            }
            return true;
        }
        // A callable/array cell stores named props in its auxiliary object (e.g. a
        // built-in function's `name`/`length`); delete there so `delete fn.length`
        // actually removes the configurable own property.
        if let Some(aux) = self.aux_for_write(handle)
            && let Some(o) = self.heap.get_mut(aux).and_then(Cell::as_object_mut)
        {
            if (o.is_sealed() || o.is_non_configurable(key)) && o.has_own_key(key) {
                return false;
            }
            o.delete(root, key);
        }
        // A callable's `name`/`length` are synthesized on read from the function
        // definition, so removing the physical slot is not enough to make the
        // property go away — record that it was deleted.
        if let Some(tomb) = fn_meta_tombstone(key)
            && (self.is_callable_cell(handle) || self.is_vm_function(handle))
        {
            self.set_hidden_property(handle, tomb, NanBox::boolean(true));
        }
        // A non-object receiver with no aux: nothing to delete, which counts as
        // success.
        true
    }

    /// `Object.preventExtensions(obj)` — disallow new properties.
    pub fn prevent_extensions(&mut self, handle: Handle) {
        if self.heap.get(handle).and_then(Cell::as_array).is_some() {
            self.non_extensible_arrays.insert(handle.to_raw());
            self.mark_array_side_state(handle);
            self.gc_side_log.push(handle.to_raw());
        } else if let Some(o) = self.heap.get_mut(handle).and_then(Cell::as_object_mut) {
            o.prevent_extensions();
        } else {
            // An aux-backed cell (function/Date/typed array/RegExp/Map/Set/Promise…)
            // records the flag on its auxiliary object; create it if absent so a
            // property-less callable/Date is still marked non-extensible.
            let aux = self.aux_object(handle);
            if let Some(o) = self.heap.get_mut(aux).and_then(Cell::as_object_mut) {
                o.prevent_extensions();
            }
        }
    }

    /// `Object.seal(obj)` — no new properties and no deletions.
    pub fn seal_object(&mut self, handle: Handle) {
        if self.heap.get(handle).and_then(Cell::as_array).is_some() {
            self.mark_array_side_state(handle);
            self.sealed_arrays.insert(handle.to_raw());
            self.gc_side_log.push(handle.to_raw());
            self.non_extensible_arrays.insert(handle.to_raw());
            self.gc_side_log.push(handle.to_raw());
            // Named (non-index) properties live in the aux object; seal them there
            // too, or `delete arr.foo` would still succeed on a sealed array (the
            // side registry only governs the index properties). Mirrors
            // [`Self::freeze_object`].
            if let Some(aux) = self.aux_for_write(handle)
                && let Some(obj) = self.heap.get_mut(aux).and_then(Cell::as_object_mut)
            {
                obj.seal();
            }
        } else if let Some(o) = self.heap.get_mut(handle).and_then(Cell::as_object_mut) {
            o.seal();
        } else {
            // An aux-backed cell (function/Date/typed array/RegExp/…) keeps its
            // properties in the aux object; seal that (create it if absent so a
            // property-less callable/Date is still sealed = non-extensible).
            let aux = self.aux_object(handle);
            if let Some(o) = self.heap.get_mut(aux).and_then(Cell::as_object_mut) {
                o.seal();
            }
        }
    }

    /// Whether the object at `handle` is extensible. A plain array is extensible
    /// unless `preventExtensions`/`seal`/`freeze` marked it; functions/classes/native
    /// callables are extensible (properties may be attached to them).
    #[must_use]
    pub fn is_extensible(&self, handle: Handle) -> bool {
        if self.heap.get(handle).and_then(Cell::as_array).is_some() {
            return !self.non_extensible_arrays.contains(&handle.to_raw());
        }
        if let Some(o) = self.heap.get(handle).and_then(Cell::as_object) {
            return o.is_extensible();
        }
        // A typed array / RegExp / Date / Map / Set / Promise is extensible by
        // default; `preventExtensions`/`seal`/`freeze` records the flag on its
        // auxiliary object.
        if matches!(
            self.heap.get(handle),
            Some(
                Cell::TypedArray { .. }
                    | Cell::RegExp { .. }
                    | Cell::Date(_)
                    | Cell::Collection { .. }
                    | Cell::Promise(_)
            )
        ) {
            return self.aux_obj(handle).is_none_or(Object::is_extensible);
        }
        // A callable (function/class/native/bound/host) is extensible by default;
        // `preventExtensions`/`seal`/`freeze` records the flag on its aux object.
        if matches!(
            self.heap.get(handle),
            Some(
                Cell::VmFunction { .. }
                    | Cell::Native(_)
                    | Cell::HostFn(_)
                    | Cell::BoundNative { .. }
            )
        ) {
            return self.aux_obj(handle).is_none_or(Object::is_extensible);
        }
        false
    }

    /// Whether the object at `handle` is sealed (or frozen).
    #[must_use]
    pub fn is_sealed(&self, handle: Handle) -> bool {
        if self.heap.get(handle).and_then(Cell::as_array).is_some() {
            return self.sealed_arrays.contains(&handle.to_raw());
        }
        if let Some(o) = self.heap.get(handle).and_then(Cell::as_object) {
            if o.is_sealed() {
                return true;
            }
        } else if self.aux_obj(handle).is_some_and(Object::is_sealed) {
            return true;
        }
        // Otherwise compute `TestIntegrityLevel(sealed)`.
        self.test_integrity_level(handle, false)
    }

    /// Whether the cell at `handle` is a callable (any flavour of function): a
    /// user function/class, a native, or a bound native.
    #[must_use]
    pub fn is_callable_cell(&self, handle: Handle) -> bool {
        matches!(
            self.heap.get(handle),
            Some(Cell::Native(_) | Cell::HostFn(_) | Cell::BoundNative { .. })
        )
    }

    /// The UTF-16 length of a String object — a `Cell::Str` primitive, or a
    /// String **wrapper** boxing one under the internal `\0prim` (PRIM_WRAP)
    /// slot — or `None` if `handle` is not a String object. Used to recognize a
    /// String exotic object's own `length` and index (`"0".."length-1"`)
    /// properties.
    pub(crate) fn string_object_len(&self, handle: Handle) -> Option<usize> {
        let sh = match self.heap.get(handle)? {
            // An ordinary object that is no wrapper is no String either.
            Cell::Object(o) if !o.is_prim_wrapper() => return None,
            Cell::Object(o) => match o.get("\u{0}prim") {
                Some(prim) => Handle::from_raw(prim.as_handle()?),
                None => handle,
            },
            Cell::Str(_) => handle,
            // An array whose side bits deny an index marker boxes none.
            Cell::Array(a) if !a.has_host_indices() => return None,
            // Any other cell (a function, an array, …) is a String object only
            // through a boxed primitive among its auxiliary properties (what
            // `get_property` reads for it: `\0prim` is no `name`/`length`).
            _ => {
                let aux = self.aux_props.get(&handle.to_raw())?;
                let prim = self.heap.get(*aux)?.as_object()?.get("\u{0}prim")?;
                Handle::from_raw(prim.as_handle()?)
            }
        };
        // Memoized on the rope. This is consulted on *every* property access on
        // a string (String exotic objects own `length` and their indices), so
        // materializing the whole string and rescanning it here made every such
        // access O(n) — `s.length` in a loop, and even a miss like `s.foo`.
        self.string_utf16_len(sh)
    }

    /// The key epoch ([`Object::key_epoch`](crate::object::Object::key_epoch))
    /// of the ordinary object at `handle`; `None` for any other cell.
    #[must_use]
    pub fn object_key_epoch(&self, handle: Handle) -> Option<u32> {
        self.heap
            .get(handle)
            .and_then(Cell::as_object)
            .map(crate::object::Object::key_epoch)
    }

    /// The key epoch (see [`object_key_epoch`](Self::object_key_epoch)) of
    /// the object holding the own properties of the cell at `handle` — the
    /// cell itself, or a non-object cell's (a function's) auxiliary object —
    /// with that object's raw handle: `None` when there is no such object.
    #[must_use]
    pub fn own_props_epoch(&self, handle: Handle) -> Option<(u64, u32)> {
        if let Some(o) = self.heap.get(handle).and_then(Cell::as_object) {
            return Some((handle.to_raw(), o.key_epoch()));
        }
        let aux = *self.aux_props.get(&handle.to_raw())?;
        let o = self.heap.get(aux)?.as_object()?;
        Some((aux.to_raw(), o.key_epoch()))
    }

    /// How many times two heap cells have swapped contents (a stamp that,
    /// with an object's [`key epoch`](Self::object_key_epoch), shows the
    /// object still has the own properties it had).
    #[must_use]
    pub fn cell_swap_count(&self) -> u32 {
        self.cell_swaps
    }

    /// Whether the object at `handle` has an own property `key` (including
    /// accessors) — the `in` operator.
    #[must_use]
    pub fn has_own(&self, handle: Handle, key: &str) -> bool {
        if self.vm_fn_meta_value(handle, key).is_some() {
            return true;
        }
        // A **String exotic object** (a String primitive or wrapper) has own
        // `length` and index (`"0".."length-1"`) properties (StringGetOwnProperty),
        // so `"abc".hasOwnProperty(0)` / `0 in new String("abc")` are true. A
        // wrapper may also carry named own props, so fall through on a miss.
        if let Some(slen) = self.string_object_len(handle) {
            if key == "length" {
                return true;
            }
            if let Ok(i) = key.parse::<usize>()
                && crate::realm::is_canonical_decimal(key)
                && i < slen
            {
                return true;
            }
        }
        if let Some(o) = self.heap.get(handle).and_then(Cell::as_object) {
            return o.contains(key) || o.accessor(key).is_some();
        }
        // An array's own properties are its in-range indices and `length` (plus any
        // aux-stored named property, checked below).
        if let Some(a) = self.heap.get(handle).and_then(Cell::as_array) {
            if key == "length" {
                return true;
            }
            if let Ok(i) = key.parse::<usize>()
                && i < a.len()
                && crate::realm::is_canonical_decimal(key)
                && !a[i].is_hole()
            {
                // A present (non-hole) in-range index is an own property. A hole
                // falls through to the aux check below — `defineProperty(arr, i,
                // {get/set})` records an accessor there over an empty slot.
                return true;
            }
        }
        // A typed array's own properties are exactly its in-bounds canonical integer
        // indices (`"0".."length-1"`, ascending) — `length`/`buffer`/… are inherited
        // accessors, not own. A leading-zero / negative / fractional key is not own.
        if let Some(len) = self.typed_len(handle)
            && let Ok(i) = key.parse::<usize>()
            && i < len
            && crate::realm::is_canonical_decimal(key)
        {
            return true;
        }
        // A RegExp carries an own (synthesized) `lastIndex` data property, present
        // on every instance even before an assignment materializes an aux slot
        // (RegExpAlloc's DefinePropertyOrThrow).
        if key == "lastIndex" && matches!(self.heap.get(handle), Some(Cell::RegExp { .. })) {
            return true;
        }
        // A non-object cell: check its auxiliary props (data or accessor).
        self.aux_obj(handle)
            .is_some_and(|o| o.contains(key) || o.accessor(key).is_some())
    }

    /// Defines an accessor (getter/setter) property on the object at `handle`.
    /// For a callable cell with no inline object part (a native, e.g. the
    /// `%TypedArray%` intrinsic), the accessor is recorded on its auxiliary
    /// object so a prototype-chain `get`/`set` still resolves it.
    pub fn define_accessor(&mut self, handle: Handle, key: &str, getter: NanBox, setter: NanBox) {
        // Installing an integer-indexed accessor on the default array prototype
        // chain (`%Array.prototype%` / `%Object.prototype%`) invalidates the
        // "pristine Array.prototype ⇒ no inherited index setter" write fast path.
        if key.parse::<u32>().is_ok_and(|i| i < u32::MAX) {
            let ap = self.array_proto_intrinsic;
            if Some(handle) == ap || ap.and_then(|p| self.object_proto(p)) == Some(handle) {
                self.proto_index_accessor_dirty = true;
            }
        }
        if let Some(o) = self.heap.get_mut(handle).and_then(Cell::as_object_mut) {
            o.define_accessor(key, getter, setter);
            return;
        }
        let aux = self.aux_object(handle);
        self.note_aux_key(handle, key);
        if let Some(o) = self.heap.get_mut(aux).and_then(Cell::as_object_mut) {
            o.define_accessor(key, getter, setter);
        }
    }

    /// A new configurable accessor `key` on the ordinary object at `handle`,
    /// which has no own property of that name: clearing the key's attribute
    /// marks, [`define_accessor`](Self::define_accessor) and marking its
    /// enumerability, in one step ([`Object::define_new_accessor`]).
    /// `false`, having done nothing, for any other cell or an integer-like
    /// key (whose define may touch the array-prototype facts).
    pub(crate) fn define_fresh_accessor(
        &mut self,
        handle: Handle,
        key: &str,
        (getter, setter): (NanBox, NanBox),
        enumerable: bool,
    ) -> bool {
        // (What `define_accessor` parses as an index starts with a digit or `+`.)
        if key
            .as_bytes()
            .first()
            .is_some_and(|&b| b.is_ascii_digit() || b == b'+')
        {
            return false;
        }
        match self.heap.get_mut(handle) {
            Some(Cell::Object(o)) => {
                o.define_new_accessor(key, getter, setter, enumerable);
                true
            }
            _ => false,
        }
    }

    /// Removes any accessor for `key` on `handle` (so a redefined data property
    /// takes precedence over a former getter/setter). For a callable/array cell with
    /// no inline object part, the accessor lives in the auxiliary object — clear it
    /// there too (e.g. converting an array index's getter/setter back to data).
    pub fn clear_accessor(&mut self, handle: Handle, key: &str) {
        if let Some(o) = self.heap.get_mut(handle).and_then(Cell::as_object_mut) {
            o.clear_accessor(key);
            return;
        }
        if let Some(aux) = self.aux_for_write(handle)
            && let Some(o) = self.heap.get_mut(aux).and_then(Cell::as_object_mut)
        {
            o.clear_accessor(key);
        }
    }

    /// `CreateDataProperty(handle, key, value)` on an extensible object whose
    /// own `key`, if any, is configurable (object spread's and object rest's
    /// own fresh object): an own accessor under `key` is replaced by the data
    /// property (keeping the key's place in the own-key order), else it is
    /// [`set_property`](Self::set_property).
    pub(crate) fn create_data_over_accessor(&mut self, handle: Handle, key: &str, value: NanBox) {
        if self
            .props_object(handle)
            .is_some_and(|o| o.accessor(key).is_some())
        {
            self.clear_accessor(handle, key);
        }
        self.set_property(handle, key, value);
    }

    /// Removes the stored data slot for `key` on `handle` (without the
    /// non-configurable guard of [`delete_property`](Realm::delete_property)) — used
    /// when `defineProperty` converts an existing data property into an accessor and
    /// the old value must be discarded. Leaves any accessor side-list entry intact.
    pub fn delete_data_slot(&mut self, handle: Handle, key: &str) {
        let root = Rc::clone(&self.root_shape);
        if let Some(o) = self.heap.get_mut(handle).and_then(Cell::as_object_mut) {
            o.delete_data(root, key);
            return;
        }
        if let Some(aux) = self.aux_for_write(handle)
            && let Some(o) = self.heap.get_mut(aux).and_then(Cell::as_object_mut)
        {
            o.delete_data(root, key);
        }
    }

    /// Starts unified own-key order tracking on `handle`'s property-bearing cell,
    /// seeding it with the current key order (a no-op once tracking is active).
    /// `defineProperty` calls this *before* converting an existing data property to
    /// an accessor, so the deleted-then-re-added key keeps its original insertion
    /// position in `[[OwnPropertyKeys]]` instead of being appended at the end.
    pub fn ensure_key_order(&mut self, handle: Handle) {
        if let Some(o) = self.heap.get_mut(handle).and_then(Cell::as_object_mut) {
            o.ensure_key_order();
            return;
        }
        if let Some(aux) = self.aux_for_write(handle)
            && let Some(o) = self.heap.get_mut(aux).and_then(Cell::as_object_mut)
        {
            o.ensure_key_order();
        }
    }

    /// Whether the cell at `handle` has an auxiliary object (where an array's,
    /// RegExp's or native's own named properties live).
    #[must_use]
    pub fn has_aux_object(&self, handle: Handle) -> bool {
        self.aux_props.contains_key(&handle.to_raw())
    }

    /// The `(getter, setter)` of accessor `key` on `handle`, if defined. Consults
    /// a callable cell's auxiliary object (see [`define_accessor`](Realm::define_accessor))
    /// so accessors installed on a native (e.g. `%TypedArray%`'s `get [Symbol.species]`)
    /// resolve.
    #[must_use]
    pub fn accessor(&self, handle: Handle, key: &str) -> Option<(NanBox, NanBox)> {
        if let Some(o) = self.heap.get(handle).and_then(Cell::as_object) {
            return o.accessor(key);
        }
        let aux = self.aux_props.get(&handle.to_raw())?;
        self.heap.get(*aux)?.as_object()?.accessor(key)
    }

    /// The value of own **data** property `key` of the ordinary object at
    /// `handle`: `None` if it is not an object cell, `key` is an accessor, or
    /// there is no such own property. (Exotic behaviour — proxies, typed arrays,
    /// module namespaces, mapped `arguments` — is the caller's to rule out.)
    #[must_use]
    pub fn plain_own_data(&self, handle: Handle, key: &str) -> Option<NanBox> {
        let o = self.heap.get(handle)?.as_object()?;
        if o.accessor(key).is_some() {
            return None;
        }
        o.get(key)
    }

    /// Sets own property `key` to `value` on the object at `handle`. Returns
    /// `false` if the handle is stale or the cell is not an object.
    pub fn set_property(&mut self, handle: Handle, key: &str, value: NanBox) -> bool {
        let dict_threshold = self.limits.object_dictionary_threshold;
        if let Some(obj) = self.heap.get_mut(handle).and_then(Cell::as_object_mut) {
            obj.maybe_convert_to_dict(key, dict_threshold);
            obj.set(key, value);
            self.write_barrier(handle, value);
            return true;
        }
        // Arrays, user functions, and native functions carry auxiliary named
        // properties (e.g. static methods on a built-in constructor); other
        // primitives (strings, numbers, …) reject property writes.
        let aux_eligible = self.aux_eligible(handle);
        if aux_eligible {
            let aux = self.aux_object(handle);
            self.note_aux_key(handle, key);
            if let Some(o) = self.heap.get_mut(aux).and_then(Cell::as_object_mut) {
                o.maybe_convert_to_dict(key, dict_threshold);
                o.set(key, value);
            }
            self.write_barrier(aux, value);
            return true;
        }
        false
    }

    /// `CreateDataProperty(handle, key, value)` when it is a plain add or
    /// overwrite on an ordinary object cell (see [`Object::create_data_plain`]).
    /// `false`, having changed nothing, for anything else; the caller then
    /// takes `[[DefineOwnProperty]]`.
    pub fn create_data_property_plain(&mut self, handle: Handle, key: &str, value: NanBox) -> bool {
        let dict_threshold = self.limits.object_dictionary_threshold;
        let Some(obj) = self.heap.get_mut(handle).and_then(Cell::as_object_mut) else {
            return false;
        };
        if !obj.create_data_plain(key, value, dict_threshold) {
            return false;
        }
        self.write_barrier(handle, value);
        true
    }

    /// `CreateDataProperty(handle, key, value)` when `handle` is an ordinary
    /// object (`Cell::Object`) whose own `key` is already a plain writable,
    /// enumerable, configurable data property: the store of the value (see
    /// [`Object::store_existing_plain`]). `false`, having changed nothing,
    /// for anything else; the caller then takes `[[DefineOwnProperty]]`.
    pub fn store_existing_plain_data(&mut self, handle: Handle, key: &str, value: NanBox) -> bool {
        let Some(obj) = self.heap.get_mut(handle).and_then(Cell::as_object_mut) else {
            return false;
        };
        if !obj.store_existing_plain(key, value) {
            return false;
        }
        self.write_barrier(handle, value);
        true
    }

    /// `CreateDataProperty(handle, key, value)` for the common case only: the
    /// cell is an ordinary object (`Cell::Object`) that is extensible, and `key`
    /// is either absent or an existing writable, enumerable, configurable data
    /// property — so the define is exactly a plain add/overwrite, done through
    /// the site's transition cache (see [`Object::init_data_cached`]). Returns
    /// `false` (having changed nothing) for anything else; the caller then
    /// takes the full `[[DefineOwnProperty]]` path. Meant for an object
    /// literal's own fresh object, which no exotic behaviour can reach.
    pub fn init_data_property_cached(
        &mut self,
        handle: Handle,
        key: &str,
        value: NanBox,
        cache: &mut crate::ic::PropertyCache,
    ) -> bool {
        let dict_threshold = self.limits.object_dictionary_threshold;
        let Some(obj) = self.heap.get_mut(handle).and_then(Cell::as_object_mut) else {
            return false;
        };
        if !obj.init_data_cached(key, value, cache, dict_threshold) {
            return false;
        }
        self.write_barrier(handle, value);
        true
    }

    /// Like [`set_property`](Realm::set_property) but bypasses the extensibility /
    /// frozen / readonly guards (it always materializes the slot). For use by
    /// `[[DefineOwnProperty]]`, which performs its own validation and must be able
    /// to create or overwrite a data slot even on a non-extensible/frozen object
    /// (e.g. an accessor→data conversion of a configurable property).
    pub fn force_set_property(&mut self, handle: Handle, key: &str, value: NanBox) -> bool {
        let dict_threshold = self.limits.object_dictionary_threshold;
        if let Some(obj) = self.heap.get_mut(handle).and_then(Cell::as_object_mut) {
            obj.maybe_convert_to_dict(key, dict_threshold);
            obj.force_set(key, value);
            self.write_barrier(handle, value);
            return true;
        }
        if self.aux_eligible(handle) {
            let aux = self.aux_object(handle);
            self.note_aux_key(handle, key);
            if let Some(o) = self.heap.get_mut(aux).and_then(Cell::as_object_mut) {
                o.maybe_convert_to_dict(key, dict_threshold);
                o.force_set(key, value);
            }
            self.write_barrier(aux, value);
            return true;
        }
        false
    }

    /// The object cell carrying `handle`'s named properties: the cell itself when
    /// it is a plain object, otherwise its auxiliary object (a native/function/
    /// array stores its named props — and their attribute flags — there). Returns
    /// `None` when no property-bearing cell exists yet.
    fn props_object(&self, handle: Handle) -> Option<&Object> {
        if let Some(o) = self.heap.get(handle).and_then(Cell::as_object) {
            return Some(o);
        }
        self.aux_obj(handle)
    }

    /// Whether the cell at `handle` keeps its named properties (and their
    /// attribute flags) in an auxiliary object — arrays, user functions, native
    /// functions, and bound natives (first-class prototype/static methods) all do.
    fn aux_eligible(&self, handle: Handle) -> bool {
        self.heap.get(handle).is_some_and(|c| {
            c.as_array().is_some()
                || c.as_native().is_some()
                || c.as_bound_native().is_some()
                // A registered host function carries auxiliary named properties
                // too (its `prototype` when `register_constructor`ed, and any own
                // props an embedder sets on it).
                || matches!(c, Cell::HostFn(_) | Cell::VmFunction { .. })
                || matches!(c, Cell::TypedArray { .. })
                // A RegExp instance carries no inline object part, but a script may
                // set own properties on it (`re.exec = fn`, a custom `lastIndex`
                // descriptor) — and the Symbol.* methods read a user `exec`
                // override — so it stores named props in an auxiliary object.
                || matches!(c, Cell::RegExp { .. })
                // Date / Map / Set / Promise instances are ordinary (extensible)
                // objects per spec: a script may set arbitrary own properties on
                // them (`d.value = 1`), stored in an auxiliary object.
                || matches!(c, Cell::Date(_) | Cell::Collection { .. } | Cell::Promise(_))
                // A Proxy exotic object carries **private elements** (fields /
                // methods / accessors) as internal slots that bypass its traps —
                // `class Sub extends ProxyReturningBase { #f = 1 }`. They are stored
                // on and read from the proxy's own auxiliary object directly, never
                // routed through the `get`/`set`/`has` handler.
                || matches!(c, Cell::Proxy { .. })
        })
    }

    /// Marks own property `key` of the object at `handle` non-writable
    /// (`defineProperty` with `writable: false`). For a callable cell with no
    /// inline object part (a native/function), the flag is recorded on its
    /// auxiliary object so the property descriptor reports it.
    pub fn set_readonly_property(&mut self, handle: Handle, key: &str) {
        if let Some(o) = self.heap.get_mut(handle).and_then(Cell::as_object_mut) {
            o.set_readonly(key);
            return;
        }
        if self.aux_eligible(handle) {
            let aux = self.aux_object(handle);
            if let Some(o) = self.heap.get_mut(aux).and_then(Cell::as_object_mut) {
                o.set_readonly(key);
            }
        }
    }

    /// Clears the non-writable mark for `key` (used when `defineProperty`
    /// redefines a configurable property's attributes).
    pub fn clear_readonly_property(&mut self, handle: Handle, key: &str) {
        if let Some(o) = self.heap.get_mut(handle).and_then(Cell::as_object_mut) {
            o.clear_readonly(key);
            return;
        }
        if let Some(aux) = self.aux_for_write(handle)
            && let Some(o) = self.heap.get_mut(aux).and_then(Cell::as_object_mut)
        {
            o.clear_readonly(key);
        }
    }

    /// Clears the non-configurable mark for `key` (used when `defineProperty`
    /// redefines a configurable property that stays configurable).
    pub fn clear_non_configurable_property(&mut self, handle: Handle, key: &str) {
        if let Some(o) = self.heap.get_mut(handle).and_then(Cell::as_object_mut) {
            o.clear_non_configurable(key);
            return;
        }
        if let Some(aux) = self.aux_for_write(handle)
            && let Some(o) = self.heap.get_mut(aux).and_then(Cell::as_object_mut)
        {
            o.clear_non_configurable(key);
        }
    }

    /// Clears the non-enumerable mark for `key` (used when `defineProperty`
    /// redefines a configurable property to be enumerable).
    pub fn clear_hidden_property(&mut self, handle: Handle, key: &str) {
        if let Some(o) = self.heap.get_mut(handle).and_then(Cell::as_object_mut) {
            o.clear_hidden(key);
            return;
        }
        if let Some(aux) = self.aux_for_write(handle)
            && let Some(o) = self.heap.get_mut(aux).and_then(Cell::as_object_mut)
        {
            o.clear_hidden(key);
        }
    }

    /// Marks own property `key` non-configurable (it cannot be deleted). Recorded
    /// on the auxiliary object for a callable cell with no inline object part.
    pub fn set_non_configurable_property(&mut self, handle: Handle, key: &str) {
        if let Some(o) = self.heap.get_mut(handle).and_then(Cell::as_object_mut) {
            o.set_non_configurable(key);
            return;
        }
        if self.aux_eligible(handle) {
            let aux = self.aux_object(handle);
            if let Some(o) = self.heap.get_mut(aux).and_then(Cell::as_object_mut) {
                o.set_non_configurable(key);
            }
        }
    }

    /// Whether own property `key` is non-writable (frozen or read-only).
    #[must_use]
    pub fn property_is_readonly(&self, handle: Handle, key: &str) -> bool {
        if self.vm_fn_meta_value(handle, key).is_some() {
            return true;
        }
        self.props_object(handle)
            .is_some_and(|o| o.is_frozen() || o.is_readonly(key))
    }

    /// Whether own property `key` is non-configurable (frozen/sealed object, or
    /// marked `configurable: false`).
    #[must_use]
    pub fn property_is_non_configurable(&self, handle: Handle, key: &str) -> bool {
        let raw = handle.to_raw();
        // A frozen *or sealed* array makes every own index non-configurable (the
        // flag lives in the side registries, not the aux object). `length` is
        // always non-configurable for an array regardless.
        if self.frozen_arrays.contains(&raw) || self.sealed_arrays.contains(&raw) {
            return true;
        }
        self.props_object(handle)
            .is_some_and(|o| o.is_sealed() || o.is_non_configurable(key))
    }

    /// Whether own property `key` is enumerable (not marked hidden).
    #[must_use]
    pub fn property_is_enumerable(&self, handle: Handle, key: &str) -> bool {
        if self.vm_fn_meta_value(handle, key).is_some() {
            return false;
        }
        // A String exotic object's index properties (`"0".."length-1"`) are
        // enumerable, writable:false, configurable:false; `length` is
        // non-enumerable. Checked before the generic object branch (a String
        // wrapper is a `Cell::Object`).
        if let Some(slen) = self.string_object_len(handle) {
            if key == "length" {
                return false;
            }
            if let Ok(i) = key.parse::<usize>()
                && crate::realm::is_canonical_decimal(key)
                && i < slen
            {
                return true;
            }
        }
        if let Some(o) = self.heap.get(handle).and_then(Cell::as_object) {
            return !o.is_hidden(key);
        }
        // A typed-array in-range canonical integer index is an enumerable own data
        // property (ES2021+: enumerable, writable, configurable).
        if let Some((_, _, len, _)) = self.typed_view(handle)
            && let Ok(i) = key.parse::<usize>()
            && i < len
            && crate::realm::is_canonical_decimal(key)
        {
            return true;
        }
        // An array's in-range indices are enumerable by default; `length` is not.
        // A per-index `enumerable: false` set via `Object.defineProperty` is
        // recorded as a hidden flag in the auxiliary object, so consult that first.
        if let Some(a) = self.heap.get(handle).and_then(Cell::as_array) {
            if key == "length" {
                return false;
            }
            if let Ok(i) = key.parse::<usize>()
                && i < a.len()
                && crate::realm::is_canonical_decimal(key)
            {
                let hidden = self.aux_obj(handle).is_some_and(|o| o.is_hidden(key));
                return !hidden;
            }
        }
        // A named aux property (e.g. a custom property on an array/function) follows
        // its stored hidden flag. The property may be a data slot *or* an accessor
        // (a data property converted to a getter/setter keeps its enumerable flag),
        // so consult both — `contains` only sees data slots.
        self.aux_obj(handle)
            .is_some_and(|o| (o.contains(key) || o.accessor(key).is_some()) && !o.is_hidden(key))
    }

    /// Marks own property `key` non-enumerable (without changing its value).
    pub fn mark_hidden(&mut self, handle: Handle, key: &str) {
        if let Some(o) = self.heap.get_mut(handle).and_then(Cell::as_object_mut) {
            o.set_hidden(key);
            return;
        }
        // Arrays/functions/natives keep named properties — and their non-enumerable
        // flags — in their auxiliary object (e.g. a native's `name`/`length`).
        let aux_eligible = self.aux_eligible(handle);
        if aux_eligible {
            let aux = self.aux_object(handle);
            if let Some(o) = self.heap.get_mut(aux).and_then(Cell::as_object_mut) {
                o.set_hidden(key);
            }
        }
    }

    /// [`set_property`](Self::set_property) then
    /// [`mark_hidden`](Self::mark_hidden) of each `(key, value)` of `entries`,
    /// in order — a built-in prototype's or constructor's methods — with the
    /// keys added in one go when they are new (see
    /// `Object::push_hidden_data`).
    pub fn define_hidden_data_bulk(&mut self, handle: Handle, entries: &[(&str, NanBox)]) {
        let threshold = self.limits.object_dictionary_threshold;
        let target = if matches!(self.heap.get(handle), Some(Cell::Object(_))) {
            Some(handle)
        } else if self.aux_eligible(handle) {
            for &(k, _) in entries {
                self.note_aux_key(handle, k);
            }
            Some(self.aux_object(handle))
        } else {
            None
        };
        if let Some(t) = target
            && self
                .heap
                .get_mut(t)
                .and_then(Cell::as_object_mut)
                .is_some_and(|o| o.push_hidden_data(entries, threshold))
        {
            for &(_, v) in entries {
                self.write_barrier(t, v);
            }
            return;
        }
        for &(k, v) in entries {
            self.set_property(handle, k, v);
            self.mark_hidden(handle, k);
        }
    }

    /// Sets own property `key` to `value` but marks it **non-enumerable** — used
    /// for class methods, which are callable but must stay out of `Object.keys`,
    /// spread, `for-in`, and JSON.
    pub fn set_hidden_property(&mut self, handle: Handle, key: &str, value: NanBox) -> bool {
        let dict_threshold = self.limits.object_dictionary_threshold;
        if let Some(obj) = self.heap.get_mut(handle).and_then(Cell::as_object_mut) {
            obj.maybe_convert_to_dict(key, dict_threshold);
            obj.set(key, value);
            obj.set_hidden(key);
            self.write_barrier(handle, value);
            return true;
        }
        // Arrays/functions/natives carry hidden slots in their auxiliary object
        // (e.g. a VM closure's function marker), kept non-enumerable there too.
        let aux_eligible = self.aux_eligible(handle);
        if aux_eligible {
            let aux = self.aux_object(handle);
            self.note_aux_key(handle, key);
            if let Some(o) = self.heap.get_mut(aux).and_then(Cell::as_object_mut) {
                o.maybe_convert_to_dict(key, dict_threshold);
                o.set(key, value);
                o.set_hidden(key);
            }
            self.write_barrier(aux, value);
            return true;
        }
        false
    }

    /// The generational write barrier: records an old→young edge (container is
    /// in the old generation, `value` is a young heap object) in the heap's
    /// remembered set, so a minor collection keeps the young object alive.
    /// The address of the global object `g`'s own data property `key`'s value
    /// when [`set_property`](Self::set_property) of it would store exactly
    /// there (plus the write barrier): see `Object::jit_data_ptr`.
    #[cfg_attr(not(all(feature = "jit", jit_native)), allow(dead_code))]
    pub(crate) fn jit_data_ptr(&mut self, g: Handle, key: &str) -> Option<*mut NanBox> {
        self.heap.get_mut(g)?.as_object_mut()?.jit_data_ptr(key)
    }

    /// The value of the ordinary object `h`'s own **data** property `key`
    /// (no same-named accessor), which `[[Get]]` returns without running
    /// anything: the global object record's read of a property it owns
    /// (`nbvm::global_obj`). `None` for anything else.
    #[must_use]
    pub(crate) fn own_plain_data(&self, h: Handle, key: &str) -> Option<NanBox> {
        let o = self.heap.get(h)?.as_object()?;
        if is_private_key(key) || o.accessor(key).is_some() {
            return None;
        }
        o.get(key)
    }

    /// Stores `value` into the ordinary object `h`'s existing own writable
    /// data property `key` (no same-named accessor, the object not frozen),
    /// with the write barrier — exactly what `[[Set]]` with `h` as receiver
    /// does there. Returns `false`, changing nothing, for anything else.
    pub(crate) fn set_own_plain_data(&mut self, h: Handle, key: &str, value: NanBox) -> bool {
        let Some(o) = self.heap.get_mut(h).and_then(Cell::as_object_mut) else {
            return false;
        };
        if is_private_key(key)
            || o.is_frozen()
            || !o.contains(key)
            || o.is_readonly(key)
            || o.accessor(key).is_some()
        {
            return false;
        }
        o.set(key, value);
        self.write_barrier(h, value);
        true
    }

    /// The write barrier of a store of `value` into `container` that
    /// compiled code made itself (`nbvm::global_mirror`).
    #[cfg_attr(not(all(feature = "jit", jit_native)), allow(dead_code))]
    pub(crate) fn jit_write_barrier(&mut self, container: Handle, value: NanBox) {
        self.write_barrier(container, value);
    }

    /// The incremental-marking half of [`write_barrier`](Self::write_barrier),
    /// for a store whose generational barrier was its borrow's tail form
    /// (`Heap::get_mut_append`), which the full barrier would undo.
    fn shade_stored(&mut self, value: NanBox) {
        if let Some(marker) = self.incremental.as_mut()
            && let Some(raw) = value.as_handle()
        {
            marker.mark_grey(Handle::from_raw(raw));
        }
    }

    /// Whether a store into `container` needs [`write_barrier`](Self::write_barrier)
    /// at all: it is old (an old-to-young edge would need recording) or an
    /// incremental marking is running. A copy of many values into a young
    /// object — a spread's or `Object.assign`'s fresh target — skips
    /// gathering them for the barrier (`KATAAN_BULK_BARRIER=0` never skips).
    pub(crate) fn barrier_needed(&self, container: Handle) -> bool {
        self.incremental.is_some()
            || !bulk_barrier_skip_on()
            || self.heap.age(container).is_none_or(|a| a >= gc::OLD_AGE)
    }

    /// Borrows `h` mutably for a store whose every stored value the caller
    /// then passes to [`write_barrier`](Self::write_barrier) (and that
    /// changes no other reference the cell holds): the precise barrier
    /// alone, so an old container whose stores reference no young object —
    /// a `Map` counting into numbers, say — stays out of the remembered set
    /// rather than being rescanned whole by every minor collection
    /// (`KATAAN_GC_PRECISE=0` takes the borrow's barrier too).
    #[inline]
    pub(crate) fn get_mut_for_store(&mut self, h: Handle) -> Option<&mut Cell> {
        if precise_barrier_on() {
            self.heap.get_mut_precise(h)
        } else {
            self.heap.get_mut(h)
        }
    }

    /// Whether `value` is a reference to a young object.
    #[inline]
    pub(crate) fn is_young_value(&self, value: NanBox) -> bool {
        value
            .as_handle()
            .is_some_and(|raw| self.heap.is_young(Handle::from_raw(raw)))
    }

    /// Borrows the array or collection `h` mutably to append an element or
    /// entry referencing `a` and `b` (and to change nothing else that could
    /// reference a young object): [`Heap::get_mut_append`]'s tail form of
    /// the barrier, or — when neither `a` nor `b` is a young object — no
    /// barrier at all, as [`get_mut_for_store`](Self::get_mut_for_store)
    /// (`KATAAN_GC_PRECISE=0` always takes the tail form).
    #[inline]
    pub(crate) fn get_mut_appending(
        &mut self,
        h: Handle,
        a: NanBox,
        b: NanBox,
    ) -> Option<&mut Cell> {
        if precise_barrier_on() && !self.is_young_value(a) && !self.is_young_value(b) {
            self.heap.get_mut_precise(h)
        } else {
            self.heap.get_mut_append(h, Cell::ref_len)
        }
    }

    /// [`get_mut_appending`](Self::get_mut_appending) for a store of
    /// `value` that changes the array's references only from position
    /// `from(cell)` on (an overwrite of one element, an append).
    #[inline]
    pub(crate) fn get_mut_storing_from(
        &mut self,
        h: Handle,
        value: NanBox,
        from: impl FnOnce(&Cell) -> usize,
    ) -> Option<&mut Cell> {
        if precise_barrier_on() && !self.is_young_value(value) {
            self.heap.get_mut_precise(h)
        } else {
            self.heap.get_mut_append(h, from)
        }
    }

    fn write_barrier(&mut self, container: Handle, value: NanBox) {
        if let Some(raw) = value.as_handle() {
            let target = Handle::from_raw(raw);
            self.heap.record_edge(container, target, gc::OLD_AGE);
            // Incremental (Dijkstra) barrier: shade a reference stored during a
            // marking cycle so it cannot be missed.
            if let Some(marker) = self.incremental.as_mut() {
                marker.mark_grey(target);
            }
        }
    }

    /// Interns `key`, so callers can hold a `Copy` [`Atom`] for hot property
    /// names.
    pub fn intern(&mut self, key: &str) -> Atom {
        self.atoms.intern(key)
    }

    /// The number of live objects in the heap.
    #[must_use]
    pub fn object_count(&self) -> usize {
        self.heap.len()
    }

    /// The heap's slot count, live or free: the most objects that were ever
    /// live at once (a freed slot is reused, not released).
    #[must_use]
    pub fn heap_high_water(&self) -> usize {
        self.heap.slot_capacity()
    }

    /// Whether `handle` still refers to a live object.
    #[must_use]
    pub fn is_live(&self, handle: Handle) -> bool {
        self.heap.is_live(handle)
    }

    /// All value handles held by the realm's value-reachable-only side-tables —
    /// auxiliary property objects (`aux_props`), lazily-created function
    /// prototypes/constructors (`fn_protos`/`fn_ctor`), and interned symbol objects
    /// (`symbols_by_id`). These are reachable only through the tables, so the
    /// moving collector ([`compact`](Self::compact)), which re-marks from
    /// scratch after pruning, treats every remaining value as a root.
    fn gc_side_table_values(&self) -> alloc::vec::Vec<Handle> {
        let mut r = alloc::vec::Vec::new();
        r.extend(self.aux_props.values().copied());
        r.extend(self.fn_protos.values().copied());
        r.extend(self.fn_ctor.values().copied());
        r.extend(self.intl_protos.values().copied());
        r.extend(self.symbols_by_id.values().copied());
        r.extend(self.unit_strings.iter().flatten().copied());
        r.extend(self.literal_ropes.iter().flatten().map(|(_, _, h)| *h));
        // Host persistent handles keep their (object) values alive across calls,
        // and scoped host code's handle stack its values within one.
        r.extend(
            self.host_persistent
                .iter()
                .flatten()
                .chain(self.host_roots.handles.iter())
                .filter_map(|nb| nb.as_handle().map(Handle::from_raw)),
        );
        self.weak.roots(&mut r, false);
        // Forward-safety JIT shadow roots (empty today — see `jit_shadow_roots`).
        r.extend(
            self.jit_shadow_roots
                .iter()
                .filter_map(|nb| nb.as_handle().map(Handle::from_raw)),
        );
        r
    }

    /// Every handle the **realm itself** must keep alive independently of the
    /// program's own roots: the intrinsic prototypes it stamps onto new cells,
    /// the explicit `[[Prototype]]` overrides of non-object callables, the
    /// lazily-materialized class and `Intl` prototypes, and the embedder's
    /// pinned values.
    ///
    /// Deliberately over-approximate — these are all O(intrinsics)-sized and a
    /// spurious root only costs retention, whereas a missing one frees a live
    /// object. Callers append their own roots and pass the union to
    /// [`collect`](Self::collect).
    ///
    /// The `[[Prototype]]` overrides (`native_protos`) are not among them: a
    /// full collection ([`collect_with`](Self::collect_with)) expands them
    /// as the weak-key table they are, a value live while its key is. (As
    /// strong roots they kept every created realm's `Function.prototype`,
    /// and with it the realm, alive for good.)
    pub fn gc_roots(&self, out: &mut Vec<Handle>) {
        self.gc_roots_but_native_protos(out);
        out.extend(self.vm_fn_meta.iter().map(|(n, _)| *n));
        // The `WeakRef` targets kept for the current job, the owed cleanups.
        self.weak.roots(out, false);
    }

    /// [`gc_roots`](Self::gc_roots) for a **minor** collection: the same, but
    /// of the explicit `[[Prototype]]` overrides only those recorded since the
    /// last collection (every other one was a root of that collection, so is
    /// old, and a minor collection need not trace an old root). There is one
    /// override per collection, `Map`, `Set`, `Date`, typed array... ever
    /// made: rooting them all made each minor collection's cost grow with
    /// the number of such objects alive. Every change to the table logs its
    /// key in `gc_side_log` (a compaction, which leaves young survivors
    /// young, asks for the whole table instead: `gc_side_walk_all`).
    fn gc_roots_minor(&self, out: &mut Vec<Handle>) {
        self.gc_roots_but_native_protos(out);
        self.weak.roots(out, true);
        // (The function names registered since the last collection; all of
        // them after a compaction, which keeps ages.)
        let fresh = if self.gc_side_walk_all || !fn_meta_watermark() {
            0
        } else {
            self.vm_fn_meta_old.min(self.vm_fn_meta.len())
        };
        out.extend(self.vm_fn_meta[fresh..].iter().map(|(n, _)| *n));
        if self.gc_side_walk_all {
            out.extend(self.native_protos.values().copied());
        } else {
            out.extend(
                self.gc_side_log
                    .iter()
                    .filter_map(|raw| self.native_protos.get(raw).copied()),
            );
        }
    }

    /// [`gc_roots`](Self::gc_roots) but for the `native_protos` values.
    fn gc_roots_but_native_protos(&self, out: &mut Vec<Handle>) {
        out.extend(
            [
                self.default_object_proto,
                self.typed_array_intrinsic,
                self.array_buffer_proto_intrinsic,
                self.function_proto_intrinsic,
                self.throw_type_error_intrinsic,
                self.array_proto_intrinsic,
                self.root_array_proto,
                self.promise_proto_intrinsic,
                self.symbol_proto_intrinsic,
                self.bigint_proto_intrinsic,
                self.string_proto_intrinsic,
                self.number_proto_intrinsic,
                self.boolean_proto_intrinsic,
                self.vm_array_iter.iter_proto,
                self.vm_array_iter.next_fn,
            ]
            .into_iter()
            .flatten(),
        );
        // (The main realm's: a created realm's lives while its realm does,
        // and is dropped with it, see `prune_values_fns`.)
        out.extend(self.vm_array_iter.values_fns.first().copied());
        self.for_in_cache_roots(out);
        out.extend(
            self.key_strings
                .iter()
                .flatten()
                .flat_map(|(_, ks, _)| ks.iter())
                .chain(
                    self.dict_key_strings
                        .iter()
                        .flatten()
                        .flat_map(|(_, _, ks)| ks.iter()),
                )
                .filter_map(|k| k.as_handle().map(Handle::from_raw)),
        );
        out.extend(self.unit_strings.iter().flatten().copied());
        out.extend(self.type_name_strings.iter().flatten().copied());
        out.extend(self.literal_ropes.iter().flatten().map(|(_, _, h)| *h));
        self.lit_cell_roots(out);
        // Explicit prototype links for cells with no inline object part, and the
        // class prototypes: both are keyed by an identity the heap graph does not
        // reach, so their values are strong roots.
        out.extend(self.typed_len_protos.iter().copied());
        out.extend(self.vm_fn_default_proto);
        out.extend(self.regexp_default_proto);
        out.extend(self.promise_default_proto);
        out.extend(
            self.coll_default
                .iter()
                .flatten()
                .flat_map(|&(c, p)| [c, p]),
        );
        out.extend(self.intl_protos.values().copied());
        // Host-pinned values and the JIT's spilled temporaries.
        out.extend(
            self.host_persistent
                .iter()
                .flatten()
                .chain(self.jit_shadow_roots.iter())
                .chain(self.host_roots.vals.iter())
                .chain(self.host_roots.handles.iter())
                .filter_map(|nb| nb.as_handle().map(Handle::from_raw)),
        );
        // Register files VM frames lent to an accessor they run.
        self.host_roots.lent_values(|v| {
            if let Some(h) = v.as_handle() {
                out.push(Handle::from_raw(h));
            }
        });
        // What audited host segments made (`Heap::pins`, `Heap::pinned`).
        out.extend(self.heap.pinned().iter().copied());
        // Deliberately **not** included: `aux_props`, `fn_protos`, `fn_ctor` and
        // `symbols_by_id`. Those are weak-key (ephemeron) tables that
        // [`collect`](Self::collect) expands and prunes itself; strong-rooting
        // their values would pin one closure per function id (and every symbol
        // ever minted) forever. A minor collection expands and prunes them the
        // same way, with every old key presumed alive.
    }

    /// Objects allocated since the last collection — the input to the
    /// allocation-pressure trigger. A safepoint compares it against
    /// [`gc_next_threshold`](Self::gc_next_threshold) before doing the (much more
    /// expensive) work of building a root set.
    /// Opens an audited host segment's allocation pinning (`Heap::pins`);
    /// returns what [`alloc_segment_close`](Self::alloc_segment_close) takes.
    #[inline]
    pub(crate) fn alloc_segment_open(&mut self) -> (bool, usize) {
        self.heap.segment_open()
    }

    /// Closes [`alloc_segment_open`](Self::alloc_segment_open)'s segment.
    #[inline]
    pub(crate) fn alloc_segment_close(&mut self, s: (bool, usize)) {
        self.heap.segment_close(s);
    }

    /// Before an audited segment runs user code that may collect (pins what
    /// it allocated so far); returns what
    /// [`alloc_segment_resume`](Self::alloc_segment_resume) takes.
    #[inline]
    pub(crate) fn alloc_segment_call(&mut self) -> bool {
        self.heap.segment_call()
    }

    /// After [`alloc_segment_call`](Self::alloc_segment_call)'s user code.
    #[inline]
    pub(crate) fn alloc_segment_resume(&mut self, active: bool) {
        self.heap.segment_resume(active);
    }

    /// How many allocations are pinned (a mark for [`unpin_allocs_to`](Self::unpin_allocs_to)).
    #[inline]
    pub(crate) fn pinned_allocs(&mut self) -> usize {
        self.heap.pinned_len()
    }

    /// Releases the allocations pinned since `mark`.
    #[inline]
    pub(crate) fn unpin_allocs_to(&mut self, mark: usize) {
        self.heap.unpin_to(mark);
    }

    #[must_use]
    pub const fn gc_pressure(&self) -> usize {
        self.heap.allocs_since_gc()
    }

    /// The allocation count at which the next [`maybe_collect`](Self::maybe_collect)
    /// will actually collect.
    #[must_use]
    pub const fn gc_next_threshold(&self) -> usize {
        self.gc_threshold
    }

    /// Runs a collection **iff** enough has been allocated since the last one
    /// (see `gc_threshold`), and re-arms the trigger. `roots` must be the
    /// complete root set for the calling safepoint — the realm's own
    /// [`gc_roots`](Self::gc_roots) are added here, so callers supply only the
    /// program-side roots.
    ///
    /// Returns the [`Stats`] when a cycle ran. The check itself is a load and a
    /// compare, so putting it on a hot safepoint costs nothing when it does not
    /// fire.
    pub fn maybe_collect(&mut self, roots: &[Handle]) -> Option<Stats> {
        if self.heap.allocs_since_gc() < self.gc_threshold {
            return None;
        }
        self.maybe_collect_with(roots, &mut |_, _| {}, &mut |_| {})
    }

    /// Whether [`maybe_collect_with`](Self::maybe_collect_with) would collect
    /// now (allocation pressure reached the threshold).
    #[must_use]
    pub const fn gc_due(&self) -> bool {
        self.heap.allocs_since_gc() >= self.gc_threshold
    }

    /// Tells the collector about memory outside the object heap: `delta`
    /// bytes allocated (positive) or freed (negative) — an `ArrayBuffer`'s
    /// backing store, a WebAssembly linear memory. Allocation does not count
    /// towards the object-count trigger, so without this a loop creating
    /// large buffers grows the process long before a collection runs. Once
    /// the external bytes allocated since the last full collection reach the
    /// live external bytes it left (at least [`GC_EXTERNAL_MIN`]), the next
    /// safepoint runs a full collection.
    ///
    /// [`Realm::new_bytes`] and the other byte-store constructors report
    /// their own allocations; an embedder reports memory it keeps elsewhere
    /// on behalf of heap objects (and [`set_external_offheap`](Self::set_external_offheap)
    /// after a collection).
    pub fn adjust_external_memory(&mut self, delta: isize) {
        let d = delta.unsigned_abs();
        if delta <= 0 {
            self.ext.live = self.ext.live.saturating_sub(d);
            return;
        }
        self.ext.seen = true;
        self.ext.live = self.ext.live.saturating_add(d);
        self.ext.since_gc = self.ext.since_gc.saturating_add(d);
        if self.ext.since_gc >= self.ext.limit.max(GC_EXTERNAL_MIN) {
            self.ext.force_major = true;
            // Due at the next safepoint (compiled code reads the same pair).
            self.gc_threshold = self.gc_threshold.min(self.heap.allocs_since_gc());
        }
    }

    /// Reports the external bytes held off the heap on behalf of heap objects
    /// (the WebAssembly store's linear memories) as they stand now — after a
    /// collection, once what it freed is gone — so the next external budget
    /// counts them.
    pub fn set_external_offheap(&mut self, bytes: usize) {
        self.ext.live = self
            .ext
            .live
            .saturating_sub(self.ext.offheap)
            .saturating_add(bytes);
        self.ext.offheap = bytes;
        if self.ext.since_gc == 0 {
            self.ext.limit = self.ext.live.max(GC_EXTERNAL_MIN);
        }
    }

    /// The external-memory accounting as `(estimated live bytes, bytes
    /// allocated since the last full collection, budget)`.
    #[must_use]
    pub fn external_memory(&self) -> (usize, usize, usize) {
        (
            self.ext.live,
            self.ext.since_gc,
            self.ext.limit.max(GC_EXTERNAL_MIN),
        )
    }

    /// After a full collection: recounts the live external bytes (every
    /// surviving byte store, plus what is held off the heap) and re-arms the
    /// external budget.
    ///
    /// The scan enumerates the heap, so it reads with `peek`: under
    /// `KATAAN_GC_VERIFY` the objects just freed stay in their slots, and
    /// visiting them is not a use of a collected handle.
    fn recount_external(&mut self) {
        if !self.ext.seen {
            return;
        }
        let mut bytes = 0usize;
        for i in 0..self.heap.slot_capacity() {
            if let Some(h) = self.heap.live_handle_at(i as u32)
                && let Some(Cell::Bytes(b)) = self.heap.peek(h)
            {
                bytes = bytes.saturating_add(b.len());
            }
        }
        self.ext.live = bytes.saturating_add(self.ext.offheap);
        self.ext.since_gc = 0;
        self.ext.force_major = false;
        self.ext.limit = self.ext.live.max(GC_EXTERNAL_MIN);
    }

    /// Whether the next collection [`maybe_collect_with`](Self::maybe_collect_with)
    /// runs is a full one: always without generations, whenever an
    /// incremental marking cycle is in flight, once the heap has outgrown the
    /// last full collection's live set (old objects that died are reclaimed
    /// only then), and every fourth under a pinned threshold. Otherwise it
    /// is a minor one, whose roots need not include old objects.
    #[must_use]
    pub fn next_collection_is_major(&self) -> bool {
        !self.gc_generational
            || self.ext.force_major
            || self.incremental.is_some()
            || self.heap.len() >= self.gc_major_limit
            || (self.gc_threshold_pinned.is_some() && self.gc_cycles % 4 == 3)
    }

    /// Whether `h` is a live object of the young generation (allocated since
    /// the last collection).
    #[must_use]
    pub fn is_young(&self, h: Handle) -> bool {
        self.heap.age(h).is_some_and(|a| a < gc::OLD_AGE)
    }

    /// Whether `KATAAN_GC_VERIFY` is on.
    #[must_use]
    pub fn gc_verify(&self) -> bool {
        self.heap.gc_verify()
    }

    /// Reports a broken collector invariant (see `Heap::report_gc_violation`).
    #[cold]
    pub fn report_gc_violation(&self, what: core::fmt::Arguments<'_>) {
        self.heap.report_gc_violation(what);
    }

    /// [`maybe_collect`](Self::maybe_collect) with the external weak-key hooks of
    /// [`collect_with`](Self::collect_with).
    pub fn maybe_collect_with(
        &mut self,
        roots: &[Handle],
        extern_expand: &mut dyn FnMut(&dyn gc::LiveSet, &mut Vec<Handle>),
        extern_prune: &mut dyn FnMut(&dyn gc::LiveSet),
    ) -> Option<Stats> {
        if self.heap.allocs_since_gc() < self.gc_threshold {
            return None;
        }
        let pinned = self.gc_threshold_pinned;
        let major = self.next_collection_is_major();
        let mut all: Vec<Handle> = roots.to_vec();
        if !self.vm_gen_running.is_empty() || self.vm_gen_native_n != 0 {
            self.root_running_frames(&mut all);
        }
        // The thread's JIT register stack, scrubbed above its top: here, the
        // door every collection goes through, not at each caller (a caller
        // that forgot the scrub let a later collection find dead handles in
        // it).
        crate::nbvm::jit_stack_collection_roots(&mut all);
        if major {
            self.gc_roots(&mut all);
        } else {
            self.gc_roots_minor(&mut all);
        }
        self.gc_cycles = self.gc_cycles.wrapping_add(1);
        let stats = if major {
            self.collect_with(&all, extern_expand, extern_prune)
        } else {
            self.collect_minor_with(&all, extern_expand, extern_prune)
        };
        // (Every function name rooted above is old now.)
        self.vm_fn_meta_old = self.vm_fn_meta.len();
        self.heap.reset_alloc_pressure();
        let swept_words = self.heap.take_swept_words();
        if !major {
            self.adapt_nursery(stats.marked, swept_words);
        }
        // Scaled by the live set's tracing weight, not just its object count:
        // the next full cycle re-traces all of it.
        let grown = || {
            let live = self.heap.len().max(stats.weight);
            GC_MIN_THRESHOLD.max(live.saturating_mul(GC_GROWTH))
        };
        if major {
            self.gc_major_limit = self.heap.len().saturating_add(grown());
        }
        self.gc_threshold = pinned.unwrap_or_else(|| {
            if self.gc_generational {
                self.gc_nursery
            } else {
                grown()
            }
        });
        if major {
            self.recount_external();
        }
        // Free slots for the allocations until the next collection (up to a
        // bound), so compiled code's inline allocation keeps finding one
        // (`Heap::reserve_free`).
        self.heap
            .reserve_free(self.gc_threshold.min(GC_FREE_RESERVE_MAX));
        Some(stats)
    }

    /// Resizes the nursery after a minor collection that marked `survivors`
    /// young objects out of the current nursery: doubles it when more than a
    /// quarter survived, halves it (down to [`GC_NURSERY`]) when under a
    /// sixteenth did (the gap keeps a nursery whose survival hovers near one
    /// bound from flipping size every collection) — or at once when its
    /// garbage held more than [`GC_NURSERY_GARBAGE_WORDS`] of out-of-line
    /// storage (`swept_words`), which a larger nursery would multiply.
    /// Only the collection frequency changes, never what is collected.
    fn adapt_nursery(&mut self, survivors: usize, swept_words: usize) {
        let n = self.gc_nursery;
        if swept_words > GC_NURSERY_GARBAGE_WORDS {
            self.gc_nursery = (n / 2).max(GC_NURSERY);
        } else if survivors.saturating_mul(4) > n {
            self.gc_nursery = (n * 2).min(GC_NURSERY_MAX);
        } else if survivors.saturating_mul(16) < n {
            self.gc_nursery = (n / 2).max(GC_NURSERY);
        }
    }

    /// How many times a collected object has been used since the run began, when
    /// `KATAAN_GC_VERIFY` is on (always `0` otherwise). Non-zero means the root
    /// set handed to [`maybe_collect`](Self::maybe_collect) is incomplete.
    #[must_use]
    pub fn gc_verify_hits(&self) -> usize {
        self.heap.gc_verify_hits()
    }

    /// How many collections have run (a test probe).
    #[cfg(test)]
    pub(crate) fn gc_cycle_count(&self) -> u32 {
        self.gc_cycles
    }

    /// Turns on GC-verification mode, as `KATAAN_GC_VERIFY` does (a test
    /// knob): swept objects are kept and every later use of one counted
    /// (`panic`: fatal).
    #[cfg(test)]
    pub(crate) fn enable_gc_verify(&mut self, panic: bool) {
        if !self.heap.gc_verify() {
            self.heap.enable_gc_verify(panic);
        }
    }

    /// Turns GC-verification mode off again (a test knob, for a test that
    /// observes what a real sweep frees). Only before the first collection:
    /// nothing has been recorded as swept yet.
    #[cfg(test)]
    pub(crate) fn disable_gc_verify(&mut self) {
        debug_assert_eq!(
            self.gc_cycles, 0,
            "GC verification turned off after a collection"
        );
        self.heap.disable_gc_verify();
    }

    /// Pins the allocation-pressure trigger at `n` objects, as
    /// `KATAAN_GC_THRESHOLD=<n>` does (a test knob).
    #[cfg(test)]
    pub(crate) fn pin_gc_threshold(&mut self, n: usize) {
        self.gc_threshold = n;
        self.gc_threshold_pinned = Some(n);
    }

    /// Pins `value` as a **persistent handle** and returns its slot index (see
    /// `host_persistent`). The value survives GC and stays
    /// valid across compaction until [`release_persistent`](Self::release_persistent).
    /// A freed slot is reused before growing the table.
    pub fn persist(&mut self, value: NanBox) -> u32 {
        if let Some(i) = self.host_persistent_free.pop() {
            self.host_persistent[i as usize] = Some(value);
            i
        } else {
            self.host_persistent.push(Some(value));
            (self.host_persistent.len() - 1) as u32
        }
    }

    /// Reads the current value of persistent handle `idx` (`None` if the slot was
    /// released or never allocated). The returned `NanBox` reflects any relocation
    /// the collector has applied.
    #[must_use]
    pub fn persistent(&self, idx: u32) -> Option<NanBox> {
        self.host_persistent.get(idx as usize).copied().flatten()
    }

    /// Releases persistent handle `idx`, so its value is no longer a GC root and the
    /// slot can be reused. A double release / unknown index is a harmless no-op.
    pub fn release_persistent(&mut self, idx: u32) {
        if let Some(slot) = self.host_persistent.get_mut(idx as usize)
            && slot.take().is_some()
        {
            self.host_persistent_free.push(idx);
        }
    }

    /// Attaches opaque `state` to the object at `handle` (replacing any previous
    /// state), keyed weakly by the handle (see `host_native_state`).
    pub fn set_native_state(
        &mut self,
        handle: Handle,
        state: alloc::boxed::Box<dyn core::any::Any>,
    ) {
        self.host_native_state.insert(handle.to_raw(), state);
        self.gc_side_log.push(handle.to_raw());
    }

    /// Borrows the native state attached to `handle`, downcast to `T`
    /// (`None` if absent or a different type).
    #[must_use]
    pub fn native_state<T: core::any::Any>(&self, handle: Handle) -> Option<&T> {
        self.host_native_state
            .get(&handle.to_raw())
            .and_then(|b| b.downcast_ref::<T>())
    }

    /// Removes and returns the native state attached to `handle` (running no
    /// finalizer — the caller owns the box).
    pub fn take_native_state(
        &mut self,
        handle: Handle,
    ) -> Option<alloc::boxed::Box<dyn core::any::Any>> {
        self.host_native_state.remove(&handle.to_raw())
    }

    /// Pushes, into `extra`, the value handles of every side-table entry whose
    /// **key is live** (reachable from the real roots) — the ephemeron rule a
    /// weak-key map needs: an entry's value is a root only while its key is alive.
    /// Handed the heap so it can find symbols still referenced as object property
    /// keys (`\0sym:{id}`), which are *not* otherwise reachable through the graph.
    /// Never pushes keys, so a dead key stays collectable.
    #[allow(clippy::too_many_arguments)] // one ref per side-table, to fit split borrows
    /// Drops the created realms' `%Array.prototype.values%` the collection
    /// left dead (their realm with them); the first, the main realm's, stays.
    fn prune_values_fns(ai: &mut VmArrayIterIntrinsics, live: &dyn gc::LiveSet) {
        let mut first = true;
        ai.values_fns
            .retain(|h| core::mem::take(&mut first) || live.contains(h));
    }

    fn ephemeron_expand(
        marked: &dyn gc::LiveSet,
        aux_props: &handle_map::HandleKeyedMap<Handle>,
        fn_protos: &alloc::collections::BTreeMap<u32, Handle>,
        fn_ctor: &alloc::collections::BTreeMap<u32, Handle>,
        extra: &mut Vec<Handle>,
    ) {
        // `aux_props`: keyed by the owning cell's handle. If that cell is live,
        // its aux object (and so its named properties) must survive.
        for (cell_raw, obj) in aux_props {
            if marked.contains(&Handle::from_raw(*cell_raw)) {
                extra.push(*obj);
            }
        }
        Self::ephemeron_expand_fn_ids(marked, fn_protos, fn_ctor, extra);
    }

    /// The id-keyed part of [`ephemeron_expand`](Self::ephemeron_expand).
    fn ephemeron_expand_fn_ids(
        marked: &dyn gc::LiveSet,
        fn_protos: &alloc::collections::BTreeMap<u32, Handle>,
        fn_ctor: &alloc::collections::BTreeMap<u32, Handle>,
        extra: &mut Vec<Handle>,
    ) {
        // `fn_ctor`/`fn_protos`: keyed by function id. The id is "live" iff the
        // most-recent function handle for it is live; then both its constructor
        // back-reference and its lazily-built `.prototype` must survive.
        for (id, fh) in fn_ctor {
            if marked.contains(fh) {
                extra.push(*fh);
                if let Some(proto) = fn_protos.get(id) {
                    extra.push(*proto);
                }
            }
        }
    }

    /// The symbols `cell` uses as property keys, pushed into `out`: a symbol is
    /// live if its handle is reachable directly, *or* if a live object still
    /// uses it as a property key (stored as the string `\0sym:{id}`, which
    /// carries no handle edge). The collector calls this for every object it
    /// marks ([`gc::mark_with_ephemerons_scan`]).
    ///
    /// Inlined into the mark loops for its common answer, nothing: no symbol
    /// is keyed by id at all, or the cell is no object, or an object with no
    /// out-of-line part (so no dictionary or accessor) whose layout holds no
    /// Symbol key.
    #[inline]
    fn symbol_key_edges(
        symbols_by_id: &alloc::collections::BTreeMap<u64, Handle>,
        cell: &Cell,
        out: &mut Vec<Handle>,
    ) {
        if symbols_by_id.is_empty() {
            return;
        }
        if let Some(obj) = cell.as_object()
            && obj.may_have_symbol_keys()
        {
            Self::symbol_key_edges_of(symbols_by_id, obj, out);
        }
    }

    /// [`Self::symbol_key_edges`] of an object that may have Symbol keys.
    #[inline(never)]
    fn symbol_key_edges_of(
        symbols_by_id: &alloc::collections::BTreeMap<u64, Handle>,
        obj: &crate::object::Object,
        out: &mut Vec<Handle>,
    ) {
        obj.for_each_symbol_key(|k| {
            if let Some(idstr) = k.strip_prefix(crate::shape::SYMBOL_KEY_PREFIX)
                && let Ok(id) = idstr.parse::<u64>()
                && let Some(sym) = symbols_by_id.get(&id)
            {
                out.push(*sym);
            }
        });
    }

    /// Drops every side-table entry whose key is **not** marked-live (a dead key
    /// must not be kept alive by its own entry). `key_collectable(handle)` decides
    /// whether a given key handle is eligible for pruning this cycle — always
    /// `true` for a full collection; restricted to young-generation keys for a
    /// minor collection (an old key was not scanned, so unmarked ≠ dead). Called
    /// after the ephemeron fixpoint, so any value still kept alive by a live key
    /// is already marked.
    #[allow(clippy::too_many_arguments)] // one ref per side-table, to fit split borrows
    fn ephemeron_prune(
        marked: &dyn gc::LiveSet,
        key_collectable: &dyn Fn(Handle) -> bool,
        aux_props: &mut handle_map::HandleKeyedMap<Handle>,
        fn_protos: &mut alloc::collections::BTreeMap<u32, Handle>,
        fn_ctor: &mut alloc::collections::BTreeMap<u32, Handle>,
        symbols_by_id: &mut alloc::collections::BTreeMap<u64, Handle>,
        frozen_arrays: &mut alloc::collections::BTreeSet<u64>,
        sealed_arrays: &mut alloc::collections::BTreeSet<u64>,
        non_extensible_arrays: &mut alloc::collections::BTreeSet<u64>,
        host_native_state: &mut alloc::collections::BTreeMap<
            u64,
            alloc::boxed::Box<dyn core::any::Any>,
        >,
        tables: PruneTables<'_>,
    ) {
        let PruneTables {
            fn_source,
            length_tracking_views,
            nonwritable_array_lengths,
            sparse_array_lengths,
            native_protos,
            callable_null_protos,
            native_class_tags,
        } = tables;
        let dead = |raw: u64| {
            let h = Handle::from_raw(raw);
            key_collectable(h) && !marked.contains(&h)
        };
        for set in [
            &mut *length_tracking_views,
            &mut *nonwritable_array_lengths,
            &mut *callable_null_protos,
        ] {
            set.retain(|raw| !dead(*raw));
        }
        fn_source.retain(|raw, _| !dead(*raw));
        sparse_array_lengths.retain(|raw, _| !dead(*raw));
        native_protos.retain(|raw, _| !dead(*raw));
        native_class_tags.retain(|raw, _| !dead(*raw));
        aux_props.retain(|cell_raw, _| !dead(*cell_raw));
        frozen_arrays.retain(|raw| !dead(*raw));
        sealed_arrays.retain(|raw| !dead(*raw));
        non_extensible_arrays.retain(|raw| !dead(*raw));
        // Weak native-state entries whose object died are dropped here — running
        // the boxed state's `Drop` as the object's finalizer.
        host_native_state.retain(|cell_raw, _| !dead(*cell_raw));
        Self::ephemeron_prune_fn_ids(marked, key_collectable, fn_protos, fn_ctor);
        // `symbols_by_id` is keyed by the symbol's own handle; prune those whose
        // handle is collectable-and-dead (the expand pass has already kept any
        // symbol still referenced as a live object's property key).
        symbols_by_id.retain(|_, sh| !key_collectable(*sh) || marked.contains(sh));
    }

    /// The id-keyed part of [`ephemeron_prune`](Self::ephemeron_prune).
    fn ephemeron_prune_fn_ids(
        marked: &dyn gc::LiveSet,
        key_collectable: &dyn Fn(Handle) -> bool,
        fn_protos: &mut alloc::collections::BTreeMap<u32, Handle>,
        fn_ctor: &mut alloc::collections::BTreeMap<u32, Handle>,
    ) {
        // `fn_ctor`/`fn_protos` are id-keyed; the function handle is the key's
        // identity. Drop both when the function handle is collectable-and-dead.
        let dead_ids: alloc::vec::Vec<u32> = fn_ctor
            .iter()
            .filter(|(_, fh)| key_collectable(**fh) && !marked.contains(fh))
            .map(|(id, _)| *id)
            .collect();
        for id in dead_ids {
            fn_ctor.remove(&id);
            fn_protos.remove(&id);
        }
    }

    /// Runs a full (**major**) garbage collection, keeping everything reachable
    /// from `roots` and freeing the rest (including cycles). Survivors are
    /// promoted toward the old generation. Returns the collection statistics.
    ///
    /// The realm's value-reachable side-tables (`aux_props`, `fn_protos`,
    /// `fn_ctor`, `symbols_by_id`, and the array-integrity flag sets) are treated
    /// as **weak-key (ephemeron)** maps: an entry survives iff its key is reachable
    /// from the real roots; a surviving entry's value handles are then kept alive;
    /// an entry whose key has become unreachable is dropped (so it no longer pins
    /// its dead key's handle — fixing the unbounded side-table leak). See
    /// [`gc::mark_with_ephemerons`] and [`gc::sweep_full`].
    pub fn collect(&mut self, roots: &[Handle]) -> Stats {
        self.collect_with(roots, &mut |_, _| {}, &mut |_| {})
    }

    /// The running generators' frame cells ([`Self::vm_gen_running`]) and
    /// their registers' values as roots, and the cells back in the
    /// remembered set: compiled code stores into those registers without a
    /// barrier, so a cell a previous collection left clean may reference
    /// young objects now.
    #[cold]
    fn root_running_frames(&mut self, out: &mut Vec<Handle>) {
        let native = usize::try_from(self.vm_gen_native_n)
            .unwrap_or(GEN_NATIVE_MAX)
            .min(GEN_NATIVE_MAX);
        for i in 0..self.vm_gen_running.len() + native {
            let h = match i.checked_sub(self.vm_gen_running.len()) {
                None => self.vm_gen_running[i],
                Some(k) => Handle::from_raw(self.vm_gen_native[k]),
            };
            out.push(h);
            if let Some(Cell::Frame(f)) = self.heap.peek_mut(h) {
                out.extend(
                    f.regs
                        .iter()
                        .filter_map(|v| v.as_handle().map(Handle::from_raw)),
                );
            }
        }
    }

    /// [`collect`](Self::collect) with two hooks for **weak-key tables the realm
    /// does not own** — the interpreter's mapped-`arguments` map and its
    /// realm-of-function map are keyed by an object handle and would otherwise
    /// grow one dead entry per call.
    ///
    /// `extern_expand(marked, extra)` runs inside the ephemeron fixpoint: for each
    /// entry whose *key* is in `marked` it must push that entry's value handles
    /// into `extra` (never the key — a dead key must stay collectable).
    /// `extern_prune(marked)` runs after the fixpoint and before the sweep, and
    /// must drop every entry whose key is not in `marked`.
    pub fn collect_with(
        &mut self,
        roots: &[Handle],
        extern_expand: &mut dyn FnMut(&dyn gc::LiveSet, &mut Vec<Handle>),
        extern_prune: &mut dyn FnMut(&dyn gc::LiveSet),
    ) -> Stats {
        self.regexp_lend_clear();
        self.aux_links_clear(None);
        let Self {
            heap,
            aux_props,
            fn_protos,
            fn_ctor,
            symbols_by_id,
            frozen_arrays,
            sealed_arrays,
            non_extensible_arrays,
            host_native_state,
            fn_source,
            length_tracking_views,
            nonwritable_array_lengths,
            sparse_array_lengths,
            native_protos,
            callable_null_protos,
            native_class_tags,
            gc_side_log,
            gc_symbol_log,
            owed_fn_protos,
            owed_fn_protos_old,
            vm_array_iter,
            weak,
            created_fns,
            realm_defaults,
            ..
        } = self;
        // The weak collections are ephemeron tables too (`weak_coll`).
        let mut wscan = weak.scan_full(heap);
        // Phase 1 — mark from the real roots, expanding the weak-key side-tables
        // to a fixpoint (an entry's value is a root only while its key is live).
        let marked = gc::mark_with_ephemerons_scan(
            heap,
            roots.iter().copied(),
            |cell, out| Self::scan_edges(symbols_by_id, realm_defaults, cell, out),
            |heap, marked, extra| {
                wscan.expand(heap, marked, extra);
                Self::ephemeron_expand(marked, aux_props, fn_protos, fn_ctor, extra);
                // (Not rooted by `gc_roots`: see there.)
                for (key, proto) in &*native_protos {
                    if marked.contains(&Handle::from_raw(*key)) {
                        extra.push(*proto);
                    }
                }
                // (With the per-slot realm table of functions: which
                // created realms have one marked.)
                extern_expand(
                    &gc::MarksWithFns {
                        marked,
                        fns: created_fns,
                    },
                    extra,
                );
            },
        );
        extern_prune(&marked);
        // The per-slot realm table's entries of the functions about to be
        // swept (a linear pass beside the marks).
        for (i, b) in created_fns.iter_mut().enumerate() {
            if *b != 0 && !gc::LiveSet::contains_index(&marked, i) {
                *b = 0;
            }
        }
        let dead = weak.prune_find(heap, &wscan, &marked, true);
        weak_coll::WeakState::prune_apply(heap, dead);
        Self::prune_values_fns(vm_array_iter, &marked);
        // The owing closures list is weak; every survivor ends old.
        owed_fn_protos.retain(|h| marked.contains(&Handle::from_raw(*h)));
        *owed_fn_protos_old = owed_fn_protos.len();
        // Phase 2 — drop every entry whose key is unmarked (full collection: an
        // unmarked key is genuinely dead, so no generation guard is needed).
        // Every table is walked whole, and every survivor ends old.
        gc_side_log.clear();
        aux_props.clear_fresh();
        gc_symbol_log.clear();
        Self::ephemeron_prune(
            &marked,
            &|_| true,
            aux_props,
            fn_protos,
            fn_ctor,
            symbols_by_id,
            frozen_arrays,
            sealed_arrays,
            non_extensible_arrays,
            host_native_state,
            PruneTables {
                fn_source,
                length_tracking_views,
                nonwritable_array_lengths,
                sparse_array_lengths,
                native_protos,
                callable_null_protos,
                native_class_tags,
            },
        );
        // Phase 3 — sweep the unmarked objects and promote the survivors.
        let stats = gc::sweep_full(heap, &marked);
        self.prune_created_fns(false);
        self.collect_finalizations();
        stats
    }

    /// Runs a **minor** (generational) collection — reclaims only short-lived
    /// objects in the young generation (allocated since the last collection),
    /// presuming every old one alive (see [`gc::collect_minor_with`]). Cheap
    /// when most allocation is short-lived. Returns the statistics.
    pub fn collect_minor(&mut self, roots: &[Handle]) -> Stats {
        self.collect_minor_with(roots, &mut |_, _| {}, &mut |_| {})
    }

    /// [`collect_minor`](Self::collect_minor) with the weak-key hooks of
    /// [`collect_with`](Self::collect_with), which see a [`gc::MinorLive`]:
    /// every old object counts as alive. The realm's own weak-key tables are
    /// expanded and pruned the same way, so a young key that died takes its
    /// entry with it and an old one keeps its value.
    ///
    /// Under `KATAAN_GC_VERIFY` the generational invariant is checked first
    /// (a whole-heap walk): every old object outside the remembered set
    /// references no young one.
    pub fn collect_minor_with(
        &mut self,
        roots: &[Handle],
        extern_expand: &mut dyn FnMut(&dyn gc::LiveSet, &mut Vec<Handle>),
        extern_prune: &mut dyn FnMut(&dyn gc::LiveSet),
    ) -> Stats {
        self.regexp_lend_clear();
        self.aux_links_clear(None);
        let Self {
            heap,
            aux_props,
            fn_protos,
            fn_ctor,
            symbols_by_id,
            frozen_arrays,
            sealed_arrays,
            non_extensible_arrays,
            host_native_state,
            fn_source,
            length_tracking_views,
            nonwritable_array_lengths,
            sparse_array_lengths,
            native_protos,
            callable_null_protos,
            native_class_tags,
            gc_side_log,
            gc_symbol_log,
            gc_side_walk_all,
            owed_fn_protos,
            owed_fn_protos_old,
            vm_array_iter,
            weak,
            realm_defaults,
            ..
        } = self;
        use gc::LiveSet as _;
        // After a compaction (which keeps ages) old entries may hold young
        // keys and values: this collection walks the tables whole.
        let walk_all = core::mem::take(gc_side_walk_all);
        if heap.gc_verify()
            && let Some((container, target)) = gc::remembered_violation(heap, |cell, out| {
                Self::scan_edges(symbols_by_id, realm_defaults, cell, out);
                Self::weak_verify_edges(cell, out);
            })
        {
            let kind = |h: Handle| match heap.peek(h) {
                Some(Cell::Object(_)) => "object",
                Some(Cell::Array(_)) => "array",
                Some(Cell::Box(_)) => "binding box",
                Some(Cell::Frame(_)) => "suspended frame",
                Some(Cell::VmFunction { .. }) => "closure",
                Some(Cell::Env(_)) => "environment",
                Some(Cell::Collection { .. }) => "collection",
                Some(Cell::Promise(_)) => "promise",
                Some(_) => "cell",
                None => "free slot",
            };
            heap.report_gc_violation(format_args!(
                "old {} {container:?} references young {} {target:?} outside the remembered set",
                kind(container),
                kind(target)
            ));
        }
        // The young and the remembered weak collections (`weak_coll`).
        let mut wscan = weak.scan_minor(heap);
        let mark = gc::mark_minor(
            heap,
            roots,
            |cell, out| Self::scan_edges(symbols_by_id, realm_defaults, cell, out),
            |heap, live, extra| {
                wscan.expand(heap, live, extra);
                if walk_all {
                    Self::ephemeron_expand(live, aux_props, fn_protos, fn_ctor, extra);
                } else {
                    // Only the entries made since the last collection can hold
                    // a young value (see `gc_side_log`); the aux map logs its
                    // own, so no insertion site can miss one.
                    // (Liveness first: most fresh keys are short-lived
                    // closures and arrays, dead by now.)
                    for raw in aux_props.fresh_keys() {
                        if live.contains(&Handle::from_raw(*raw))
                            && let Some(obj) = aux_props.get(raw)
                        {
                            extra.push(*obj);
                        }
                    }
                    Self::ephemeron_expand_fn_ids(live, fn_protos, fn_ctor, extra);
                }
                extern_expand(live, extra);
            },
        );
        {
            // (Its liveness view is read before any entry is dropped: an
            // old key counts as alive, a young one as marked.)
            let dead = weak.prune_find(heap, &wscan, &gc::MinorLive(heap), false);
            weak_coll::WeakState::prune_apply(heap, dead);
            let live = gc::MinorLive(heap);
            extern_prune(&live);
            Self::prune_values_fns(vm_array_iter, &live);
            // The owing closures list is weak (most entries are short-lived
            // closures, dead by now). The entries before `owed_fn_protos_old`
            // name old objects, which a minor collection does not free; every
            // survivor ends old.
            retain_from(owed_fn_protos, *owed_fn_protos_old, |h| {
                live.contains(&Handle::from_raw(h))
            });
            *owed_fn_protos_old = owed_fn_protos.len();
            let tables = PruneTables {
                fn_source,
                length_tracking_views,
                nonwritable_array_lengths,
                sparse_array_lengths,
                native_protos,
                callable_null_protos,
                native_class_tags,
            };
            if walk_all {
                Self::ephemeron_prune(
                    &live,
                    &|_| true,
                    aux_props,
                    fn_protos,
                    fn_ctor,
                    symbols_by_id,
                    frozen_arrays,
                    sealed_arrays,
                    non_extensible_arrays,
                    host_native_state,
                    tables,
                );
            } else {
                // Only the entries made since the last collection can have a
                // young (so possibly dead) key; every older key is presumed
                // alive.
                // A dead key is young, so made since the last collection,
                // and so is every entry any table holds for it: each such
                // entry was logged as made (`gc_side_log` for the other
                // tables). A key only the auxiliary map logged (a closure
                // given its `prototype`, an array given a named property)
                // therefore has an entry there alone.
                for raw in aux_props.take_fresh() {
                    if !live.contains(&Handle::from_raw(raw)) {
                        aux_props.remove(&raw);
                    }
                }
                for &raw in gc_side_log.iter() {
                    if live.contains(&Handle::from_raw(raw)) {
                        continue;
                    }
                    tables.fn_source.remove(&raw);
                    tables.length_tracking_views.remove(&raw);
                    tables.nonwritable_array_lengths.remove(&raw);
                    tables.sparse_array_lengths.remove(&raw);
                    tables.native_protos.remove(&raw);
                    tables.callable_null_protos.remove(&raw);
                    tables.native_class_tags.remove(&raw);
                    aux_props.remove(&raw);
                    frozen_arrays.remove(&raw);
                    sealed_arrays.remove(&raw);
                    non_extensible_arrays.remove(&raw);
                    // The weak native state's `Drop` is the object's finalizer.
                    host_native_state.remove(&raw);
                }
                for id in gc_symbol_log.iter() {
                    if let Some(sh) = symbols_by_id.get(id)
                        && !live.contains(sh)
                    {
                        symbols_by_id.remove(id);
                    }
                }
                Self::ephemeron_prune_fn_ids(&live, &|_| true, fn_protos, fn_ctor);
            }
        }
        // Every survivor is old now (`OLD_AGE` is one collection).
        const _: () = assert!(gc::OLD_AGE == 1, "gc_side_log assumes it");
        gc_side_log.clear();
        aux_props.clear_fresh();
        gc_symbol_log.clear();
        let stats = gc::sweep_minor(heap, mark);
        self.prune_created_fns(false);
        self.collect_finalizations();
        stats
    }

    /// Test-only: the live entry counts of the value-reachable side-tables, used
    /// to assert the weak-key pruning shrinks them back after a collection.
    #[cfg(test)]
    fn side_table_lens(&self) -> [usize; 7] {
        [
            self.aux_props.len(),
            self.fn_protos.len(),
            self.fn_ctor.len(),
            self.symbols_by_id.len(),
            self.frozen_arrays.len(),
            self.sealed_arrays.len(),
            self.non_extensible_arrays.len(),
        ]
    }

    /// Runs a **moving (compacting)** collection: keeps everything reachable from
    /// `roots`, relocates the survivors to the front of the heap (defragmenting
    /// the slot table), and rewrites every reference — including the caller's
    /// `roots`, updated in place — to the new locations. Returns the statistics.
    pub fn compact(&mut self, roots: &mut [Handle]) -> Stats {
        self.regexp_lend_clear();
        self.aux_links_clear(None);
        let n = roots.len();
        // Handles move: retire every validated chain (and the watched cell
        // set, keyed by handle; a cache re-watches on its next fill).
        crate::object::bump_proto_epoch();
        self.watched_cells = handle_map::HandleKeyedMap::new();
        // Keyed by handle too.
        self.inst_memo = inst_memo::InstMemo::default();
        // The VM's iteration intrinsics are a cache that the relocation below does
        // not forward: drop it (the VM then takes the protocol path). The
        // `@@species` key is a string, not a handle, so it survives.
        let species_key = self.vm_array_iter.species_key.take();
        let concat_spreadable_key = self.vm_array_iter.concat_spreadable_key.take();
        // The interned one-unit strings are a cache too: drop them rather than
        // forward them.
        self.unit_strings.clear();
        *self.unit_bits = [0; 256];
        self.type_name_strings.clear();
        self.literal_ropes.clear();
        self.lit_cells_retire();
        self.key_strings.clear();
        self.dict_key_strings.clear();
        self.for_in_cache_retire();
        self.vm_array_iter = VmArrayIterIntrinsics {
            species_key,
            concat_spreadable_key,
            ..VmArrayIterIntrinsics::default()
        };
        // Every table is walked whole below, and every key forwarded (the
        // logged ones are old handles). Compaction keeps ages, so a young
        // survivor's entries are not in any log: the next minor collection
        // walks the tables whole.
        self.gc_side_log.clear();
        self.gc_symbol_log.clear();
        self.gc_side_walk_all = true;

        // The side-tables are weak-key (ephemeron) maps. Run the three phases
        // sequentially so each borrows the tables at a disjoint time:
        //   1. mark from the real roots + ephemeron expansion (shared borrow);
        //   2. prune dead-key entries (mutable borrow);
        //   3. compact/relocate, marking the surviving values as extra roots and
        //      forwarding every table key/value to its new handle.
        {
            let Self {
                heap,
                aux_props,
                fn_protos,
                fn_ctor,
                symbols_by_id,
                frozen_arrays,
                sealed_arrays,
                non_extensible_arrays,
                host_native_state,
                fn_source,
                length_tracking_views,
                nonwritable_array_lengths,
                sparse_array_lengths,
                native_protos,
                callable_null_protos,
                native_class_tags,
                owed_fn_protos,
                owed_fn_protos_old,
                weak,
                realm_defaults,
                ..
            } = self;
            let mut wscan = weak.scan_full(heap);
            // (With what the weak bookkeeping holds, as phase 3 roots it.)
            let mut weak_roots = alloc::vec::Vec::new();
            weak.roots(&mut weak_roots, false);
            let marked = gc::mark_with_ephemerons_scan(
                heap,
                roots.iter().copied().chain(weak_roots),
                |cell, out| Self::scan_edges(symbols_by_id, realm_defaults, cell, out),
                |heap, marked, extra| {
                    wscan.expand(heap, marked, extra);
                    Self::ephemeron_expand(marked, aux_props, fn_protos, fn_ctor, extra);
                },
            );
            // A weak collection's dead entries go now: the moving collector
            // re-marks with every remaining entry strong (`Trace::trace_weak`),
            // which, every key left being live, marks the same set.
            let dead = weak.prune_find(heap, &wscan, &marked, true);
            weak_coll::WeakState::prune_apply(heap, dead);
            // The owing closures list is weak; the survivors move below.
            // Compaction keeps ages, so a young survivor stays young: the
            // next minor collection checks the whole list.
            owed_fn_protos.retain(|h| marked.contains(&Handle::from_raw(*h)));
            *owed_fn_protos_old = 0;
            Self::ephemeron_prune(
                &marked,
                &|_| true,
                aux_props,
                fn_protos,
                fn_ctor,
                symbols_by_id,
                frozen_arrays,
                sealed_arrays,
                non_extensible_arrays,
                host_native_state,
                PruneTables {
                    fn_source,
                    length_tracking_views,
                    nonwritable_array_lengths,
                    sparse_array_lengths,
                    native_protos,
                    callable_null_protos,
                    native_class_tags,
                },
            );
        }

        // The surviving entries' value handles are reachable only through the
        // tables, so they must be extra roots for the moving collector (which
        // re-marks from scratch); after pruning, every remaining key is live, so
        // this reproduces the same marked set.
        let extra = self.gc_side_table_values();
        let mut all: alloc::vec::Vec<Handle> = roots.iter().copied().chain(extra).collect();
        // The per-slot realm table moves with its functions.
        let tagged_fns: alloc::vec::Vec<(Handle, u8)> = self
            .created_fns
            .iter()
            .enumerate()
            .filter(|&(_, &b)| b != 0)
            .filter_map(|(i, &b)| Some((self.heap.live_handle_at(i as u32)?, b)))
            .collect();
        self.created_fns.clear();
        self.created_fns_young.clear();

        // Split the borrow so the moving collector (which takes `&mut heap`) can hand the
        // forwarding function to a closure that repairs the realm's out-of-heap handle tables.
        let Self {
            heap,
            frozen_arrays,
            sealed_arrays,
            non_extensible_arrays,
            aux_props,
            fn_protos,
            fn_ctor,
            symbols_by_id,
            intl_protos,
            host_persistent,
            host_native_state,
            host_roots,
            typed_len_protos,
            owed_fn_protos,
            coll_default,
            weak,
            created_fns,
            realm_defaults,
            ..
        } = self;
        let stats = gc::compact_with(heap, &mut all, &mut |forward| {
            weak.relocate(forward);
            for d in realm_defaults.iter_mut() {
                for h in [
                    &mut d.fn_proto,
                    &mut d.array_proto,
                    &mut d.object_proto,
                    &mut d.regexp_proto,
                    &mut d.promise_proto,
                    &mut d.keep,
                ]
                .into_iter()
                .flatten()
                {
                    *h = forward(*h);
                }
                for (c, p) in d.coll.iter_mut().flatten() {
                    *c = forward(*c);
                    *p = forward(*p);
                }
            }
            for &(h, b) in &tagged_fns {
                let i = forward(h).index() as usize;
                if i >= created_fns.len() {
                    created_fns.resize(i + 1, 0);
                }
                created_fns[i] = b;
            }
            for h in owed_fn_protos.iter_mut() {
                *h = forward(Handle::from_raw(*h)).to_raw();
            }
            for (c, p) in coll_default.iter_mut().flatten() {
                *c = forward(*c);
                *p = forward(*p);
            }
            // A live one moves with its cell; a dead one (no typed array
            // links it any more) only costs a needless validation.
            for p in typed_len_protos.iter_mut() {
                *p = forward(*p);
            }
            // A typed array's backing-buffer handle lives in the `Cell::TypedArray`
            // itself and is forwarded by the moving collector with every other cell
            // reference, so the view→buffer link survives compaction intrinsically —
            // no side registry to relocate.
            // The array integrity flag sets are keyed by the array's (relocated) handle.
            for set in [
                &mut *frozen_arrays,
                &mut *sealed_arrays,
                &mut *non_extensible_arrays,
            ] {
                let old_set = core::mem::take(set);
                for raw in old_set {
                    set.insert(forward(Handle::from_raw(raw)).to_raw());
                }
            }
            // `aux_props` is handle→handle (owning cell → aux object); forward both.
            let old_aux = core::mem::replace(aux_props, handle_map::HandleKeyedMap::new_logged());
            for (cell_raw, obj) in old_aux {
                aux_props.insert(forward(Handle::from_raw(cell_raw)).to_raw(), forward(obj));
            }
            // `fn_protos`/`fn_ctor`/`symbols_by_id` are id→handle: keys are stable ids, only
            // the (relocated) value handles need forwarding.
            for v in fn_protos.values_mut() {
                *v = forward(*v);
            }
            for v in fn_ctor.values_mut() {
                *v = forward(*v);
            }
            // `intl_protos` is id→handle (constructor native id → its `.prototype`):
            // the keys are stable ids, only the relocated value handles need forwarding.
            for v in intl_protos.values_mut() {
                *v = forward(*v);
            }
            for v in symbols_by_id.values_mut() {
                *v = forward(*v);
            }
            // Host persistent handles: forward each pinned *object* value so the
            // slot the embedder reads through stays valid after relocation.
            for slot in host_persistent
                .iter_mut()
                .flatten()
                .chain(host_roots.handles.iter_mut())
            {
                if let Some(raw) = slot.as_handle() {
                    *slot = NanBox::handle(forward(Handle::from_raw(raw)).to_raw());
                }
            }
            // Native-state is keyed by the owning object's handle; forward the key
            // (the boxed value is opaque Rust data, not a cell reference).
            let old_ns = core::mem::take(host_native_state);
            for (cell_raw, state) in old_ns {
                host_native_state.insert(forward(Handle::from_raw(cell_raw)).to_raw(), state);
            }
        });
        roots.copy_from_slice(&all[..n]);
        stats
    }

    /// Runs an **incremental** collection: marks in step-bounded slices of at
    /// most `step_budget` objects each (rather than one stop-the-world pass),
    /// then sweeps. Equivalent result to [`collect`](Realm::collect); the
    /// step-based [`IncrementalMarker`](gc::IncrementalMarker) is what lets the
    /// pause be bounded / interleaved with execution.
    pub fn collect_incremental(&mut self, roots: &[Handle], step_budget: usize) -> Stats {
        self.regexp_lend_clear();
        self.aux_links_clear(None);
        let before = self.heap.len();
        let mut marker = gc::IncrementalMarker::new(roots);
        while !marker.step(&self.heap, step_budget.max(1)) {}
        let swept = marker.sweep(&mut self.heap);
        self.prune_created_fns(true);
        Stats {
            marked: before - swept,
            swept,
            weight: before - swept,
        }
    }

    /// Begins an **interleaved** incremental collection: installs a marker
    /// seeded from `roots` whose write barrier is now active, so mutation
    /// (`set_property`/`set_element`/…) between steps stays sound. Pair with
    /// [`incremental_step`](Realm::incremental_step) and
    /// [`incremental_finish`](Realm::incremental_finish).
    pub fn incremental_start(&mut self, roots: &[Handle]) {
        self.regexp_lend_clear();
        self.aux_links_clear(None);
        self.incremental = Some(gc::IncrementalMarker::new(roots));
        self.jit_marking = true;
    }

    /// Advances the active interleaved marker by up to `step_budget` objects.
    /// Returns `true` when marking is complete. A no-op (`true`) if no cycle is
    /// active.
    pub fn incremental_step(&mut self, step_budget: usize) -> bool {
        // Split the borrow: the marker scans the heap immutably.
        let Some(mut marker) = self.incremental.take() else {
            return true;
        };
        let done = marker.step(&self.heap, step_budget.max(1));
        self.incremental = Some(marker);
        done
    }

    /// Finishes the interleaved cycle: sweeps everything marking did not reach,
    /// clears the active marker, and returns the statistics. A no-op (empty
    /// stats) if no cycle is active.
    pub fn incremental_finish(&mut self) -> Stats {
        let Some(marker) = self.incremental.take() else {
            return Stats::default();
        };
        self.jit_marking = false;
        let before = self.heap.len();
        let swept = marker.sweep(&mut self.heap);
        self.prune_created_fns(true);
        Stats {
            marked: before - swept,
            swept,
            weight: before - swept,
        }
    }

    // --- value operations (the VM's `+`, `ToString`, `===` over heap values) ---

    /// Whether `v` is a heap string.
    #[must_use]
    pub(crate) fn is_string(&self, v: NanBox) -> bool {
        v.as_handle()
            .and_then(|raw| self.heap.get(Handle::from_raw(raw)))
            .is_some_and(|c| c.as_str().is_some())
    }

    /// The rope view of `v` for concatenation: a string cell's own rope (shared,
    /// so concatenation stays O(1)), or a fresh leaf from its `ToString`.
    fn rope_of(&self, v: NanBox) -> Rope {
        if let Some(raw) = v.as_handle()
            && let Some(rope) = self.heap.get(Handle::from_raw(raw)).and_then(Cell::as_str)
        {
            return rope.clone();
        }
        if let Some(n) = v.as_number() {
            return self.number_rope(n);
        }
        Rope::from(self.to_display_string(v).as_str())
    }

    /// ECMAScript `ToString` for display: numbers/booleans/null/undefined render
    /// directly; a string yields its text; an array joins its elements with
    /// `","`; a plain object is `"[object Object]"`.
    #[must_use]
    pub fn to_display_string(&self, v: NanBox) -> alloc::string::String {
        self.to_display_string_seen(v, &mut Vec::new())
    }

    /// `to_display_string` tracking the array/proxy handles currently being
    /// rendered, so a self-referential array (`a.push(a); a.toString()`) renders
    /// the recursive element as empty — per `Array.prototype.join`'s cycle rule —
    /// instead of overflowing the stack.
    pub(crate) fn to_display_string_seen(
        &self,
        v: NanBox,
        seen: &mut Vec<Handle>,
    ) -> alloc::string::String {
        use crate::nanbox::Unpacked;
        match v.unpack() {
            Unpacked::Undefined => "undefined".into(),
            Unpacked::Null => "null".into(),
            Unpacked::Bool(b) => {
                if b {
                    "true".into()
                } else {
                    "false".into()
                }
            }
            Unpacked::Number(n) => js_number_string(n),
            Unpacked::Handle(raw) => match self.heap.get(Handle::from_raw(raw)) {
                Some(Cell::Str(r)) => r.materialize(),
                Some(Cell::Array(elems)) => {
                    let h = Handle::from_raw(raw);
                    // A circular reference back to this array renders empty; so
                    // does nesting past the depth cap, so a deep acyclic array
                    // cannot overflow the host stack here.
                    if seen.contains(&h)
                        || (seen.len() >= self.limits.max_display_depth
                            || crate::stack::exhausted())
                    {
                        return alloc::string::String::new();
                    }
                    seen.push(h);
                    let elems = elems.clone();
                    let parts: Vec<alloc::string::String> = elems
                        .iter()
                        .map(|e| {
                            // A hole-ish nullish element renders empty, per `Array#join`.
                            if matches!(e.unpack(), Unpacked::Undefined | Unpacked::Null) {
                                alloc::string::String::new()
                            } else {
                                self.to_display_string_seen(*e, seen)
                            }
                        })
                        .collect();
                    seen.pop();
                    parts.join(",")
                }
                // A Temporal instance is an ordinary object carrying a hidden
                // data slot; render the tagged placeholder (its own `toString`
                // handles real stringification on the interpreter method path).
                Some(Cell::Object(o)) if o.get(TEMPORAL_SLOT).is_some() => {
                    match self.temporal_at(Handle::from_raw(raw)) {
                        Some(t) => alloc::format!("[object Temporal.{}]", t.kind.type_name()),
                        None => "[object Object]".into(),
                    }
                }
                Some(Cell::Object(_) | Cell::Env(_) | Cell::Box(_) | Cell::Frame(_)) => {
                    "[object Object]".into()
                }
                // A callable stringifies as `Function.prototype.toString` would —
                // the retained literal source text (ECMA-262 20.2.3.5) when the
                // function was defined from source, else the NativeFunction form
                // `function name() { [native code] }`. A class likewise reproduces
                // its `class … { … }` source (it has no valid NativeFunction
                // fallback), or `class Name { }` when no source is retained. The
                // name is read from the own `name` property when materialized (else
                // empty). This keeps `"" + fn` / `String(fn)` consistent with
                // `fn.toString()`.
                Some(Cell::VmFunction { .. } | Cell::Native(_) | Cell::HostFn(_)) => {
                    let h = Handle::from_raw(raw);
                    if let Some(src) = self.fn_source(h) {
                        return src.into();
                    }
                    let name = self
                        .get_property(h, "name")
                        .filter(|v| !matches!(v.unpack(), Unpacked::Undefined))
                        .map(|v| self.to_display_string_seen(v, seen))
                        .unwrap_or_default();
                    let seg = native_fn_name_segment(&name);
                    alloc::format!("function {seg}() {{ [native code] }}")
                }
                Some(Cell::Collection { is_set, .. }) => {
                    if *is_set {
                        "[object Set]".into()
                    } else {
                        "[object Map]".into()
                    }
                }
                Some(Cell::BoundNative { .. }) => {
                    let h = Handle::from_raw(raw);
                    let name = self
                        .get_property(h, "name")
                        .filter(|v| !matches!(v.unpack(), Unpacked::Undefined))
                        .map(|v| self.to_display_string_seen(v, seen))
                        .unwrap_or_default();
                    let seg = native_fn_name_segment(&name);
                    alloc::format!("function {seg}() {{ [native code] }}")
                }
                Some(Cell::Promise(_)) => "[object Promise]".into(),
                Some(Cell::Date(ms)) => {
                    if ms.is_finite() {
                        date_to_iso(*ms)
                    } else {
                        alloc::string::String::from("Invalid Date")
                    }
                }
                // The Temporal data carrier is an internal hidden-slot cell that
                // is never a user-visible value; it cannot reach this display path
                // (its owning instance is a `Cell::Object`), but the match is
                // exhaustive, so report the tagged placeholder for completeness.
                Some(Cell::TemporalData(t)) => {
                    alloc::format!("[object Temporal.{}]", t.kind.type_name())
                }
                Some(Cell::RegExp { source, flags, .. }) => {
                    alloc::format!("/{}/{flags}", crate::wtf8::to_string_lossy(source))
                }
                Some(Cell::Symbol { description, .. }) => {
                    // A no-argument `Symbol()` carries the reserved `\0nodesc`
                    // sentinel description (an undefined `.description`); render it
                    // as `Symbol()`. The test is for that exact sentinel, not merely
                    // a leading NUL — `Symbol("\0")` has the one-character
                    // description `"\0"` and stringifies as `Symbol(\0)`.
                    if &**description == crate::nbexec::SYMBOL_NO_DESC {
                        alloc::string::String::from("Symbol()")
                    } else {
                        alloc::format!("Symbol({})", key_display(description))
                    }
                }
                Some(Cell::BigInt(n)) => alloc::format!("{n}"),
                // A typed-array view stringifies as its comma-joined decoded
                // elements (`Array#join` semantics over the shared bytes); the raw
                // byte backing is internal and never directly displayed. Decode
                // each element straight to its string (no heap allocation), so this
                // stays a `&self` method even for the BigInt element kinds.
                Some(Cell::TypedArray {
                    buffer,
                    byte_offset,
                    length,
                    kind,
                    ..
                }) => {
                    let (buffer, byte_offset, length, kind) =
                        (*buffer, *byte_offset, *length, *kind);
                    let size = typed_elem_size(kind);
                    let bytes = self.bytes_at(buffer);
                    let parts: Vec<alloc::string::String> = (0..length)
                        .map(|i| {
                            let start = byte_offset + i * size;
                            let mut buf = [0u8; 8];
                            let slice: &[u8] =
                                if bytes.is_some_and(|b| b.read(start, &mut buf[..size])) {
                                    &buf[..size]
                                } else {
                                    &[]
                                };

                            if is_bigint_kind(kind) {
                                alloc::format!("{}", decode_bigint_element(kind, slice))
                            } else {
                                js_number_string(decode_typed_element(kind, slice))
                            }
                        })
                        .collect();
                    parts.join(",")
                }
                Some(Cell::Bytes(_)) => alloc::string::String::new(),
                // A *callable* proxy stringifies via `Function.prototype.toString`,
                // which has no `[[SourceText]]` for an exotic Proxy object and so
                // yields the NativeFunction form — it does NOT reproduce the wrapped
                // function/class source (ECMA-262 20.2.3.5). A non-callable proxy
                // renders as its target would (e.g. `[object Object]`, array join).
                Some(Cell::Proxy { target, .. }) => {
                    let target = *target;
                    let h = Handle::from_raw(raw);
                    if seen.contains(&h)
                        || (seen.len() >= self.limits.max_display_depth
                            || crate::stack::exhausted())
                    {
                        return alloc::string::String::new();
                    }
                    if self.is_callable_cell(target) {
                        let name = self
                            .get_property(target, "name")
                            .filter(|v| !matches!(v.unpack(), Unpacked::Undefined))
                            .map(|v| self.to_display_string_seen(v, seen))
                            .unwrap_or_default();
                        let seg = native_fn_name_segment(&name);
                        return alloc::format!("function {seg}() {{ [native code] }}");
                    }
                    seen.push(h);
                    let s = self.to_display_string_seen(NanBox::handle(target.to_raw()), seen);
                    seen.pop();
                    s
                }
                None => "undefined".into(), // stale handle
            },
        }
    }

    /// The ECMAScript `+` operator (the cases this model covers): number + number
    /// is numeric addition; if either side is a string it is string
    /// concatenation, producing a new heap string built by joining ropes (so a
    /// loop of `+` stays O(1) per step). Other combinations coerce to string for
    /// now (full `ToPrimitive` arrives with the boxed primitives).
    pub fn add(&mut self, a: NanBox, b: NanBox) -> NanBox {
        // The non-throwing wrapper (used by callers without an error channel):
        // an over-length string concatenation degrades to the spec error value's
        // text rather than corrupting a length or OOM-ing. Callers that can throw
        // use [`Realm::add_checked`] to surface the proper `RangeError`.
        self.add_checked(a, b).unwrap_or_else(|| {
            let handle = self
                .heap
                .alloc(Cell::Str(Rope::from("Invalid string length")));
            NanBox::handle(handle.to_raw())
        })
    }

    /// ECMAScript `+`, returning `None` when a string concatenation would
    /// exceed the maximum representable string length (so the caller throws a
    /// `RangeError`) instead of overflowing the cached length / OOM-ing.
    ///
    /// `None` is returned when the concatenated string would exceed
    /// [`crate::rope::MAX_STRING_LEN`].
    pub fn add_checked(&mut self, a: NanBox, b: NanBox) -> Option<NanBox> {
        if let (Some(x), Some(y)) = (a.as_number(), b.as_number()) {
            return Some(NanBox::number(x + y));
        }
        if let Some(v) = self.add_str_int(a, b) {
            return Some(v);
        }
        // A string operand keeps the O(1) rope concatenation path.
        if self.is_string(a) || self.is_string(b) {
            // `"item" + i` / `i + "px"`: one short leaf and an integer join
            // directly into one new leaf.
            if let Some(joined) = self
                .add_leaf_number(a, b, false)
                .or_else(|| self.add_leaf_number(b, a, true))
            {
                let handle = self.heap.alloc(Cell::Str(joined));
                return Some(NanBox::handle(handle.to_raw()));
            }
            let combined = self.rope_of(a).try_concat(&self.rope_of(b))?;
            let handle = self.heap.alloc(Cell::Str(combined));
            return Some(NanBox::handle(handle.to_raw()));
        }
        // Any other heap value (array, object): `+` is string concatenation
        // after `ToPrimitive` — our arrays/objects stringify (`[1,2] + [3,4]`
        // → "1,23,4", `{} + "!"` → "[object Object]!").
        if a.as_handle().is_some() || b.as_handle().is_some() {
            let left = self.to_display_string(a);
            let right = self.to_display_string(b);
            if left
                .len()
                .checked_add(right.len())
                .is_none_or(|n| n > crate::rope::MAX_STRING_LEN)
            {
                return None;
            }
            let mut combined = left;
            combined.push_str(&right);
            let handle = self.heap.alloc(Cell::Str(Rope::from(combined.as_str())));
            return Some(NanBox::handle(handle.to_raw()));
        }
        // Primitives only (bool/null/undefined): numeric.
        Some(NanBox::number(self.to_number(a) + self.to_number(b)))
    }

    /// ECMAScript `ToNumber` (the cases this model covers): numbers pass
    /// through; `true`/`false` → `1`/`0`; `null` → `0`; `undefined` → `NaN`; a
    /// string is parsed (blank → `0`, a numeric literal → its value, else
    /// `NaN`); objects/arrays → `NaN` (full `ToPrimitive` arrives later).
    #[must_use]
    pub fn to_number(&self, v: NanBox) -> f64 {
        use crate::nanbox::Unpacked;
        match v.unpack() {
            Unpacked::Number(n) => n,
            Unpacked::Bool(b) => {
                if b {
                    1.0
                } else {
                    0.0
                }
            }
            Unpacked::Null => 0.0,
            Unpacked::Undefined => f64::NAN,
            Unpacked::Handle(raw) => {
                match self.heap.get(Handle::from_raw(raw)).and_then(Cell::as_str) {
                    Some(rope) => {
                        // A flat run of 1-15 decimal digits is that integer
                        // exactly (StringToNumber of a StrUnsignedDecimalLiteral
                        // of at most 15 digits rounds nothing).
                        if let Some(b) = rope.as_leaf_bytes()
                            && (1..=15).contains(&b.len())
                            && b.iter().all(u8::is_ascii_digit)
                        {
                            let n = b.iter().fold(0u64, |n, d| n * 10 + u64::from(d - b'0'));
                            return n as f64;
                        }
                        // A flat string without lone surrogates is read in
                        // place; anything else is copied out first.
                        let owned;
                        let s: &str = match rope.as_leaf_bytes().map(core::str::from_utf8) {
                            Some(Ok(s)) => s,
                            _ => {
                                owned = rope.materialize();
                                &owned
                            }
                        };
                        let t = s.trim_matches(is_js_whitespace);
                        if t.is_empty() {
                            return 0.0;
                        }
                        // `0x`/`0o`/`0b`-prefixed integer strings parse by radix.
                        let radixed = match t.get(0..2) {
                            Some("0x" | "0X") => Some((16, &t[2..])),
                            Some("0o" | "0O") => Some((8, &t[2..])),
                            Some("0b" | "0B") => Some((2, &t[2..])),
                            _ => None,
                        };
                        if let Some((radix, body)) = radixed {
                            return i64::from_str_radix(body, radix).map_or(f64::NAN, |n| n as f64);
                        }
                        js_str_to_f64(t)
                    }
                    // A `Date` coerces to its millisecond timestamp (so `b - a`
                    // yields an elapsed-ms difference); any other object coerces
                    // via ToPrimitive (its `toString`/`valueOf`) then ToNumber —
                    // so `[5] - 2` is `3` and `{} * 1` is `NaN`.
                    None => match self.date_at(Handle::from_raw(raw)) {
                        Some(ms) => ms,
                        None => self.number_from_str(&self.to_display_string(v)),
                    },
                }
            }
        }
    }

    /// The ECMAScript abstract relational comparison `a < b`: if *both* operands
    /// are strings they compare lexicographically by code point; otherwise both
    /// are coerced with `ToNumber`. Returns `None` when the result is undefined
    /// (a `NaN` operand) — the caller turns that into `false`.
    #[must_use]
    /// Parses a string to a number with the same rules as `ToNumber` over a
    /// string (radix prefixes, trimming, empty → 0).
    fn number_from_str(&self, s: &str) -> f64 {
        let t = s.trim_matches(is_js_whitespace);
        if t.is_empty() {
            return 0.0;
        }
        let radixed = match t.get(0..2) {
            Some("0x" | "0X") => Some((16, &t[2..])),
            Some("0o" | "0O") => Some((8, &t[2..])),
            Some("0b" | "0B") => Some((2, &t[2..])),
            _ => None,
        };
        if let Some((radix, body)) = radixed {
            return i64::from_str_radix(body, radix).map_or(f64::NAN, |n| n as f64);
        }
        js_str_to_f64(t)
    }

    fn compare(&self, a: NanBox, b: NanBox) -> Option<core::cmp::Ordering> {
        // Fast path: two real string cells compare by their WTF-8 bytes, with no
        // `String` allocation (a single-leaf string borrows its bytes zero-copy).
        // WTF-8 byte order matches UTF-16 code-unit order across the BMP, the
        // accepted basis for JS string ordering here, and — unlike a lossy
        // `materialize()` — keeps lone surrogates distinct.
        if let (Some(ha), Some(hb)) = (a.as_handle(), b.as_handle()) {
            let ca = self.heap.get(Handle::from_raw(ha)).and_then(Cell::as_str);
            let cb = self.heap.get(Handle::from_raw(hb)).and_then(Cell::as_str);
            if let (Some(ra), Some(rb)) = (ca, cb) {
                let (ba, bb) = (rope_bytes(ra), rope_bytes(rb));
                // JS string ordering is by UTF-16 code unit. WTF-8 byte order
                // matches that across the BMP (and for lone surrogates), *except*
                // for astral characters (U+10000+): their 4-byte forms sort after
                // 3-byte BMP bytes, yet their surrogate code units (U+D800..U+DFFF)
                // sort *before* U+E000..U+FFFF. Take the zero-alloc byte fast path
                // unless an astral char (a 0xF0..0xF4 lead byte) is present, and
                // only then compare by code unit.
                let astral = ba.iter().chain(bb.iter()).any(|&b| b >= 0xF0);
                return Some(if astral {
                    crate::wtf8::utf16_units(&ba).cmp(crate::wtf8::utf16_units(&bb))
                } else {
                    ba.cmp(&bb)
                });
            }
        }
        // The abstract relational comparison applies ToPrimitive(Number) to each
        // operand: a string (or an object that stringifies, e.g. an array or plain
        // object) yields a string; everything else (numbers, booleans, and Dates —
        // whose `valueOf` is the timestamp) yields a number. If *both* sides are
        // strings they compare lexicographically; otherwise both compare as numbers.
        enum P {
            S(alloc::string::String),
            N(f64),
        }
        let prim = |this: &Self, v: NanBox| -> P {
            if this.is_string(v) {
                return P::S(this.to_display_string(v));
            }
            if let Some(raw) = v.as_handle() {
                let h = Handle::from_raw(raw);
                let is_str_cell = this.heap.get(h).and_then(Cell::as_str).is_some();
                if !is_str_cell && this.date_at(h).is_none() {
                    // array / plain object / function → ToPrimitive → toString.
                    return P::S(this.to_display_string(v));
                }
            }
            P::N(this.to_number(v))
        };
        match (prim(self, a), prim(self, b)) {
            (P::S(sa), P::S(sb)) => Some(sa.cmp(&sb)),
            (pa, pb) => {
                let n = |p: P, this: &Self| match p {
                    P::N(n) => n,
                    P::S(s) => this.number_from_str(&s),
                };
                n(pa, self).partial_cmp(&n(pb, self)) // None on NaN
            }
        }
    }

    /// `a < b` (boolean).
    #[must_use]
    pub fn less_than(&self, a: NanBox, b: NanBox) -> NanBox {
        NanBox::boolean(self.compare(a, b) == Some(core::cmp::Ordering::Less))
    }

    /// `a <= b` (boolean).
    #[must_use]
    pub fn less_equal(&self, a: NanBox, b: NanBox) -> NanBox {
        NanBox::boolean(matches!(
            self.compare(a, b),
            Some(core::cmp::Ordering::Less | core::cmp::Ordering::Equal)
        ))
    }

    /// `a > b` (boolean).
    #[must_use]
    pub fn greater_than(&self, a: NanBox, b: NanBox) -> NanBox {
        NanBox::boolean(self.compare(a, b) == Some(core::cmp::Ordering::Greater))
    }

    /// `a >= b` (boolean).
    #[must_use]
    pub fn greater_equal(&self, a: NanBox, b: NanBox) -> NanBox {
        NanBox::boolean(matches!(
            self.compare(a, b),
            Some(core::cmp::Ordering::Greater | core::cmp::Ordering::Equal)
        ))
    }

    /// `a - b` (numeric, both coerced with `ToNumber`).
    #[must_use]
    pub fn sub(&self, a: NanBox, b: NanBox) -> NanBox {
        NanBox::number(self.to_number(a) - self.to_number(b))
    }

    /// `a * b` (numeric).
    #[must_use]
    pub fn mul(&self, a: NanBox, b: NanBox) -> NanBox {
        NanBox::number(self.to_number(a) * self.to_number(b))
    }

    /// `a / b` (numeric; division by zero yields ±∞ / `NaN` per IEEE-754).
    #[must_use]
    pub fn div(&self, a: NanBox, b: NanBox) -> NanBox {
        NanBox::number(self.to_number(a) / self.to_number(b))
    }

    /// `a % b` (the ECMAScript remainder, which follows the sign of the
    /// dividend — Rust's `%` on `f64` matches).
    #[must_use]
    pub fn rem(&self, a: NanBox, b: NanBox) -> NanBox {
        NanBox::number(self.to_number(a) % self.to_number(b))
    }

    /// `a ** b` (exponentiation): ECMAScript `Number::exponentiate`, computed
    /// by the engine's own platform-independent [`crate::common::fmath::pow`].
    #[must_use]
    pub fn pow(&self, a: NanBox, b: NanBox) -> NanBox {
        NanBox::number(crate::common::fmath::pow(
            self.to_number(a),
            self.to_number(b),
        ))
    }

    /// Unary `-a` (numeric negation).
    #[must_use]
    pub fn neg(&self, a: NanBox) -> NanBox {
        NanBox::number(-self.to_number(a))
    }

    /// Unary `!a` (logical negation via `ToBoolean`).
    #[must_use]
    pub fn logical_not(&self, a: NanBox) -> NanBox {
        NanBox::boolean(!self.truthy(a))
    }

    /// JS truthiness, heap-aware: `false`/`0`/`NaN`/`null`/`undefined` and the
    /// **empty string** are falsy; every other value (including non-empty
    /// strings and all objects) is truthy. `NanBox::to_boolean` alone can't see
    /// that a boxed string is empty, so string handles are checked here.
    #[must_use]
    #[inline]
    pub fn truthy(&self, v: NanBox) -> bool {
        // The common results first (a comparison's boolean), inline.
        if v == NanBox::boolean(true) {
            return true;
        }
        if v == NanBox::boolean(false) {
            return false;
        }
        match v.as_handle() {
            Some(raw) => self.truthy_heap(raw),
            None => v.to_boolean(),
        }
    }

    /// [`Self::truthy`] of a heap value.
    fn truthy_heap(&self, raw: u64) -> bool {
        let h = Handle::from_raw(raw);
        // Emptiness is O(1) on the rope (cached length) — never materialize the
        // whole string just to test it. `Cell::as_str` + `Rope::is_empty` are
        // both allocation-free, so this runs on every `if`/`while`/`&&`/`||`/
        // `??`/ternary without copying the string.
        // (One lookup of the cell, its value borrowed, not copied.)
        match self.heap.get(h) {
            Some(Cell::Str(r)) => !r.is_empty(),
            Some(Cell::BigInt(n)) => !n.is_zero(), // `0n` is falsy
            // An [[IsHTMLDDA]] exotic object (`document.all`) is falsy.
            Some(Cell::Object(o)) => !o.has_any_brand(1 << 1),
            _ => true,
        }
    }

    /// Whether the value at `handle` is an **`[[IsHTMLDDA]]`** exotic object (the
    /// Annex-B `document.all` value): an ordinary object carrying the hidden
    /// `HTMLDDA_SLOT` brand. Such an object lies about `typeof` (`"undefined"`),
    /// is falsy, is loosely equal to `null`/`undefined`, and is callable.
    #[must_use]
    pub fn is_html_dda(&self, handle: Handle) -> bool {
        // Only an ordinary object can carry the brand; skip the property lookup
        // for every other cell kind so the hot `typeof`/`truthy` paths stay cheap.
        matches!(self.heap.get(handle), Some(Cell::Object(o)) if o.has_any_brand(1 << 1))
    }

    /// The `typeof` string for any value: primitives via the box
    /// (`"undefined"`/`"boolean"`/`"number"`/`"object"` for null), and heap
    /// values via their cell (`"string"` for strings, `"object"` otherwise).
    #[must_use]
    pub fn type_of_value(&self, v: NanBox) -> &'static str {
        match v.as_handle() {
            Some(raw) => {
                let h = Handle::from_raw(raw);
                // The two commonest cells, which every probe below would
                // answer the same way: a VM closure is a function whatever
                // its auxiliary properties hold, and a string with none (so
                // no function marker) is a string.
                match self.heap.get(h) {
                    Some(Cell::VmFunction { .. }) => return "function",
                    Some(Cell::Str(_)) if !self.aux_props.contains_key(&raw) => return "string",
                    // An ordinary object: the probes below, by its layout's
                    // brand flags rather than by property lookups.
                    // (Brand bits: `BRAND_KEYS[1]` the `[[IsHTMLDDA]]` slot,
                    // `[2]` / `[3]` a bound function's / a VM closure's
                    // marker.)
                    Some(Cell::Object(o)) => {
                        return if o.has_any_brand(1 << 1) {
                            "undefined"
                        } else if o.has_any_brand((1 << 2) | (1 << 3))
                            || self.is_function_proto_intrinsic(h)
                        {
                            "function"
                        } else {
                            "object"
                        };
                    }
                    // An array owns a marker key (below) only in its
                    // auxiliary object: without one it is an object.
                    Some(Cell::Array(_)) if !self.aux_props.contains_key(&raw) => return "object",
                    // A built-in function is one whatever else it holds.
                    Some(Cell::Native(_) | Cell::BoundNative { .. } | Cell::HostFn(_)) => {
                        return "function";
                    }
                    _ => {}
                }
                // An [[IsHTMLDDA]] exotic object (`document.all`) reports
                // `typeof` as `"undefined"` despite being an object.
                if self.is_html_dda(h) {
                    return "undefined";
                }
                // A proxy reflects its target's `typeof` (function vs object).
                // Recurse (rather than a one-level `type_of`) so a proxy whose
                // target is itself a proxy — or a callable exotic (bound function,
                // VM closure) — is classified by walking to the underlying object.
                // Callability is fixed at proxy creation, so a *revoked* function
                // proxy still reports "function" (its target handle is retained).
                if let Some((target, _)) = self.proxy_at(h) {
                    return self.type_of_value(NanBox::handle(target.to_raw()));
                }
                // A bound function (reserved `\0bnd_t` slot) is a function.
                if self.get_property(h, "\u{0}bnd_t").is_some() {
                    return "function";
                }
                // A bytecode-VM closure is represented as an array tagged with the
                // reserved `\0vmfn` marker; `typeof` reports it as a function.
                if self.get_property(h, "\u{0}vmfn").is_some() {
                    return "function";
                }
                // `%Function.prototype%` is itself a callable function object
                // (`typeof Function.prototype === "function"`) despite being an
                // ordinary object cell.
                if self.is_function_proto_intrinsic(h) {
                    return "function";
                }
                self.heap.get(h).map_or("undefined", Cell::type_of)
            }
            None => v.type_of(),
        }
    }

    /// ECMAScript `ToInt32`.
    ///
    /// Available in the `no_std` build: `trunc` comes from
    /// [`crate::common::FloatExt`] rather than `std`, and the modulo is written
    /// out because `f64::rem_euclid` is std-only too. Both were the reason this
    /// used to be `#[cfg(feature = "std")]`, which broke the `alloc`-only build
    /// as soon as anything on the bytecode path called it.
    #[must_use]
    pub fn to_int32(&self, v: NanBox) -> i32 {
        let n = self.to_number(v);
        if !n.is_finite() || n == 0.0 {
            return 0;
        }
        // Reduce trunc(n) modulo 2^32 into [0, 2^32), then reinterpret as i32.
        // `FloatExt::trunc` is called by path, not through the trait in scope:
        // under `std` the inherent `f64::trunc` would shadow it and the import
        // would read as unused (which CI denies).
        const TWO32: f64 = 4_294_967_296.0;
        let t = crate::common::FloatExt::trunc(n);
        let m = t % TWO32;
        let m = if m < 0.0 { m + TWO32 } else { m };
        m as u32 as i32
    }

    /// ECMAScript `ToUint32`.
    #[must_use]
    pub fn to_uint32(&self, v: NanBox) -> u32 {
        self.to_int32(v) as u32
    }

    /// `ArraySetLength` length validation for an already-`ToNumber`'d value:
    /// `ToUint32(v)` must equal `ToNumber(v)` (so `-1`, `4294967296`, `1.5`,
    /// `NaN` are rejected), returning `Some(len)` or `None` when the caller must
    /// raise a `RangeError("Invalid array length")`. (The caller is responsible
    /// for firing `ToNumber`'s `valueOf`/`toString` first when `v` may be an
    /// object.) Self-contained (no `f64::trunc`) so it is available in the
    /// `no_std`/`alloc`-only build too: a valid array length is exactly an
    /// integer in `[0, 2^32-1]`, which is its own `ToUint32`.
    #[must_use]
    pub fn array_length_uint32(&self, v: NanBox) -> Option<u32> {
        let number_len = self.to_number(v);
        // A length is valid iff it is a non-negative integer below 2^32; such a
        // value already equals its ToUint32, so no modular reduction is needed.
        // `as u32` saturates an out-of-range/negative value, so the round-trip
        // equality alone rejects `-1`/`2^32`/`1.5`/`NaN`/`Infinity`.
        if number_len.is_finite() && number_len == f64::from(number_len as u32) {
            Some(number_len as u32)
        } else {
            None
        }
    }

    /// `a & b` (bitwise AND over `ToInt32`).
    #[must_use]
    pub fn bit_and(&self, a: NanBox, b: NanBox) -> NanBox {
        NanBox::number(f64::from(self.to_int32(a) & self.to_int32(b)))
    }

    /// `a | b` (bitwise OR).
    #[must_use]
    pub fn bit_or(&self, a: NanBox, b: NanBox) -> NanBox {
        NanBox::number(f64::from(self.to_int32(a) | self.to_int32(b)))
    }

    /// `a ^ b` (bitwise XOR).
    #[must_use]
    pub fn bit_xor(&self, a: NanBox, b: NanBox) -> NanBox {
        NanBox::number(f64::from(self.to_int32(a) ^ self.to_int32(b)))
    }

    /// `~a` (bitwise NOT).
    #[must_use]
    pub fn bit_not(&self, a: NanBox) -> NanBox {
        NanBox::number(f64::from(!self.to_int32(a)))
    }

    /// `a << b` (left shift; `b` masked to 5 bits, per spec).
    #[must_use]
    pub fn shl(&self, a: NanBox, b: NanBox) -> NanBox {
        NanBox::number(f64::from(self.to_int32(a) << (self.to_uint32(b) & 31)))
    }

    /// `a >> b` (sign-propagating right shift).
    #[must_use]
    pub fn shr(&self, a: NanBox, b: NanBox) -> NanBox {
        NanBox::number(f64::from(self.to_int32(a) >> (self.to_uint32(b) & 31)))
    }

    /// `a >>> b` (zero-fill right shift; result is unsigned).
    #[must_use]
    pub fn ushr(&self, a: NanBox, b: NanBox) -> NanBox {
        NanBox::number(f64::from(self.to_uint32(a) >> (self.to_uint32(b) & 31)))
    }

    /// ECMAScript abstract equality (`==`) — strict equality plus coercion:
    /// `null == undefined`; a boolean is compared as its number; a number and a
    /// string compare numerically; two references use [`strict_equals`] (string
    /// value / object identity). (Full `ToPrimitive` on objects arrives later.)
    ///
    /// [`strict_equals`]: Realm::strict_equals
    #[must_use]
    pub fn loose_equals(&self, a: NanBox, b: NanBox) -> bool {
        use crate::nanbox::Unpacked::{Bool, Handle as H, Null, Undefined};
        let (ua, ub) = (a.unpack(), b.unpack());
        let nullish = |u| matches!(u, Undefined | Null);
        // null/undefined are == to each other and to nothing else — *except* an
        // [[IsHTMLDDA]] exotic object (`document.all`), which the Abstract
        // Equality Comparison special-cases as == to both `null` and `undefined`.
        if nullish(ua) || nullish(ub) {
            if nullish(ua) && nullish(ub) {
                return true;
            }
            // The non-nullish side, if it is an [[IsHTMLDDA]] object, is == here.
            let other = if nullish(ua) { b } else { a };
            if other
                .as_handle()
                .map(Handle::from_raw)
                .is_some_and(|h| self.is_html_dda(h))
            {
                return true;
            }
            return false;
        }
        // Two references: strings by value, objects by identity.
        if matches!(ua, H(_)) && matches!(ub, H(_)) {
            return self.strict_equals(a, b);
        }
        // Booleans compare as their numeric value.
        if matches!(ua, Bool(_)) {
            return self.loose_equals(NanBox::number(self.to_number(a)), b);
        }
        if matches!(ub, Bool(_)) {
            return self.loose_equals(a, NanBox::number(self.to_number(b)));
        }
        // Remaining: number vs number, or number vs string — compare numerically.
        self.to_number(a) == self.to_number(b)
    }

    /// ECMAScript strict equality (`===`) over heap values: primitives compare
    /// by value; two strings compare by *content* (strings are primitives, so
    /// distinct allocations of `"ab"` are equal); other references compare by
    /// identity.
    #[must_use]
    pub fn strict_equals(&self, a: NanBox, b: NanBox) -> bool {
        match (a.as_handle(), b.as_handle()) {
            (Some(ha), Some(hb)) => {
                if ha == hb {
                    return true; // same heap cell
                }
                // One lookup per cell: only two Strings or two BigInts compare
                // by contents; distinct references of any other kind differ.
                match (
                    self.heap.get(Handle::from_raw(ha)),
                    self.heap.get(Handle::from_raw(hb)),
                ) {
                    // Compare the WTF-8 bytes directly: no `String` allocation, an
                    // O(1) length fast-reject, and — unlike the old lossy
                    // `materialize()` (which mapped every lone surrogate to U+FFFD,
                    // making `"\uD800" === "\uDC00"` wrongly true) — byte equality is
                    // exact.
                    (Some(Cell::Str(ra)), Some(Cell::Str(rb))) => ra.same_bytes(rb),
                    // Two distinct BigInt cells are `===` iff their mathematical
                    // values are equal (BigInts are value types, not references).
                    (Some(Cell::BigInt(ba)), Some(Cell::BigInt(bb))) => ba == bb,
                    _ => false, // distinct non-string/non-bigint references
                }
            }
            // At least one primitive: decided by the boxed value itself.
            _ => a.strict_equals(b),
        }
    }
}

/// The most entries a Map/Set without a hash index is searched by a plain
/// scan (`Realm::collection_find_ro`) instead of building the index.
pub(crate) const COLL_SCAN_MAX: usize = 8;

/// One [`Realm::hidden_slots`] memo: a layout and the slots of the
/// caller's keys there.
type HiddenMemo = (Rc<Shape>, [Option<u32>; HIDDEN_KEYS_MAX]);

/// The most keys one [`Realm::hidden_slots`] call reads.
pub(crate) const HIDDEN_KEYS_MAX: usize = 3;

/// The number of [`Realm::hidden_slots`] memos (one per caller): a
/// `DataView`'s slots (0) and its buffer's (1).
pub(crate) const HIDDEN_MEMOS: usize = 2;

/// `a == b` for byte strings, without a library call for short ones (a
/// regex literal's source and flags are a few bytes).
#[inline]
fn short_bytes_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    if a.len() > 16 {
        return a == b;
    }
    a.iter().zip(b).all(|(x, y)| x == y)
}

/// [`Vec::retain`] of `list[from..]` alone: the entries before `from` all
/// stay, unvisited.
/// Whether [`Realm::new_regexp_literal`] may make a literal without the host
/// (`KATAAN_REGEXP_LIT=0` turns it off, read once per process).
fn regexp_lit_on() -> bool {
    #[cfg(feature = "std")]
    {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("KATAAN_REGEXP_LIT").is_none_or(|v| v != "0"))
    }
    #[cfg(not(feature = "std"))]
    {
        true
    }
}

/// Whether [`Realm::get_mut_for_store`] leaves out the borrow's barrier
/// (`KATAAN_GC_PRECISE=0` keeps it; read once per process).
#[inline]
fn precise_barrier_on() -> bool {
    #[cfg(feature = "std")]
    {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("KATAAN_GC_PRECISE").is_none_or(|v| v != "0"))
    }
    #[cfg(not(feature = "std"))]
    {
        true
    }
}

/// Whether [`Realm::barrier_needed`] may answer `false` (`KATAAN_BULK_BARRIER=0`
/// turns it off, read once per process).
fn bulk_barrier_skip_on() -> bool {
    #[cfg(feature = "std")]
    {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("KATAAN_BULK_BARRIER").is_none_or(|v| v != "0"))
    }
    #[cfg(not(feature = "std"))]
    {
        true
    }
}

fn retain_from(list: &mut Vec<u64>, from: usize, mut keep: impl FnMut(u64) -> bool) {
    let from = from.min(list.len());
    let tail = &mut list[from..];
    // Up to the first entry that leaves, nothing is written.
    let Some(first) = tail.iter().position(|&x| !keep(x)) else {
        return;
    };
    let mut w = first;
    for r in first + 1..tail.len() {
        let x = tail[r];
        if keep(x) {
            tail[w] = x;
            w += 1;
        }
    }
    list.truncate(from + w);
}

/// A 64-bit finalizer (xor-shift / multiply rounds), so `Map`/`Set` keys
/// that differ only in a few bits still land far apart
/// (`Realm::collection_key_hash`).
#[inline]
fn coll_mix(mut x: u64) -> u64 {
    x ^= x >> 33;
    x = x.wrapping_mul(0xff51_afd7_ed55_8ccd);
    x ^= x >> 33;
    x = x.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    x ^ (x >> 33)
}

/// The key hash of `bytes`: word-at-a-time over them (the last word
/// zero-padded), seeded by a kind tag and the length.
fn coll_bytes_hash(tag: u64, bytes: &[u8]) -> u64 {
    const K: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut h = tag.wrapping_mul(K) ^ (bytes.len() as u64);
    let (words, rest) = bytes.as_chunks::<8>();
    for w in words {
        h = (h ^ u64::from_le_bytes(*w)).wrapping_mul(K).rotate_left(29);
    }
    if !rest.is_empty() {
        // (Zero-padded, byte by byte: no `memcpy` call.)
        let mut w = 0u64;
        for (i, b) in rest.iter().enumerate() {
            w |= u64::from(*b) << (8 * i);
        }
        h = (h ^ w).wrapping_mul(K).rotate_left(29);
    }
    coll_mix(h)
}

/// The key hash of a String: [`coll_bytes_hash`] of its text (tag 1), from
/// its node's zero-padded words when it is held there (the same value).
#[inline]
fn coll_str_hash(rope: &Rope) -> u64 {
    if coll_fast::lean_enabled()
        && let Some((len, words)) = rope.small_words()
    {
        const K: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut h = K ^ (len as u64);
        for w in &words[..len.div_ceil(8)] {
            h = (h ^ *w).wrapping_mul(K).rotate_left(29);
        }
        return coll_mix(h);
    }
    coll_bytes_hash(1, &rope_bytes(rope))
}

/// The key hash of a Number, consistent with `SameValueZero`: NaN ≡ NaN
/// and -0 ≡ +0.
#[inline]
fn coll_num_hash(n: f64) -> u64 {
    let bits = if n.is_nan() {
        f64::NAN.to_bits()
    } else if n == 0.0 {
        0f64.to_bits()
    } else {
        n.to_bits()
    };
    coll_mix(bits)
}

/// Borrows a rope's WTF-8 bytes zero-copy when it is an unconcatenated leaf, and
/// only materializes (one `Vec`) for a `Concat` tree. Used by the string-equality
/// and ordering hot paths so the overwhelmingly common single-leaf string compares
/// without allocating.
fn rope_bytes(r: &Rope) -> alloc::borrow::Cow<'_, [u8]> {
    match r.as_leaf_bytes() {
        Some(b) => alloc::borrow::Cow::Borrowed(b),
        None => alloc::borrow::Cow::Owned(r.materialize_bytes()),
    }
}

/// The hidden slot recording that a callable's `name` / `length` own property was
/// **deleted**, keyed by the property name.
///
/// Both are derived from the function definition on every read rather than stored
/// as real slots, so "no physical slot" cannot mean "no property" — otherwise
/// `delete f.length` would report success and `f.length` would immediately come
/// back. The marker is hidden (never enumerated) and lives on the function object,
/// so it is per-function and survives for as long as the function does.
#[must_use]
pub fn fn_meta_tombstone(key: &str) -> Option<&'static str> {
    match key {
        "length" => Some("\u{0}fndellen"),
        "name" => Some("\u{0}fndelname"),
        _ => None,
    }
}

/// The ECMAScript *StrWhiteSpace* set: the code points `ToNumber`, `TrimString`,
/// `parseInt`, `parseFloat` and `StringToBigInt` skip at either end of a string.
///
/// It is *WhiteSpace* ∪ *LineTerminator* — TAB/LF/VT/FF/CR, SPACE, NBSP, the `Zs`
/// category, LS/PS, and ZWNBSP (U+FEFF). Deliberately **not** Rust's
/// `char::is_whitespace` (the Unicode `White_Space` property), which differs from
/// ECMAScript in both directions: it omits U+FEFF (dropped from `White_Space` in
/// Unicode 4.0.1, but still ECMAScript white space) and it includes U+0085 (NEL,
/// which ECMAScript does not treat as white space).
#[must_use]
pub fn is_js_whitespace(c: char) -> bool {
    matches!(
        c,
        '\u{09}'..='\u{0D}'      // TAB, LF, VT, FF, CR
            | '\u{20}'           // SPACE (Zs)
            | '\u{A0}'           // NBSP (Zs)
            | '\u{1680}'         // OGHAM SPACE MARK (Zs)
            | '\u{2000}'..='\u{200A}' // EN QUAD..HAIR SPACE (Zs)
            | '\u{2028}'         // LINE SEPARATOR
            | '\u{2029}'         // PARAGRAPH SEPARATOR
            | '\u{202F}'         // NARROW NBSP (Zs)
            | '\u{205F}'         // MEDIUM MATHEMATICAL SPACE (Zs)
            | '\u{3000}'         // IDEOGRAPHIC SPACE (Zs)
            | '\u{FEFF}' // ZWNBSP
    )
}

/// Parses a (decimal, already-trimmed, non-radix) `StrDecimalLiteral` to an
/// `f64` per ECMAScript `StringToNumber`. Unlike Rust's `f64::from_str`, the
/// grammar only admits the exact word `Infinity` (optionally `+`/`-`-signed) —
/// not `inf`/`infinity`/`INFINITY` — and never `NaN`/`nan` (those are a parse
/// failure → `NaN`). Everything else defers to Rust's parser.
#[must_use]
fn js_str_to_f64(t: &str) -> f64 {
    // The Infinity word is the only alphabetic literal ECMAScript accepts.
    let body = t.strip_prefix(['+', '-']).unwrap_or(t);
    let neg = t.starts_with('-');
    if body == "Infinity" {
        return if neg {
            f64::NEG_INFINITY
        } else {
            f64::INFINITY
        };
    }
    // Reject every other token containing an ASCII letter (Rust would accept
    // `inf`/`infinity`/`nan` in any case, plus hex floats via `e`/`x` — guard the
    // alphabetic ones; `e`/`E` exponents in a numeric literal are still allowed
    // because such a token also contains digits and parses below).
    if body
        .bytes()
        .any(|b| b.is_ascii_alphabetic() && !matches!(b, b'e' | b'E'))
    {
        return f64::NAN;
    }
    t.parse::<f64>().unwrap_or(f64::NAN)
}

/// Renders a number as ECMAScript `Number::toString(x, 10)`: `±Infinity`,
/// `NaN`, and for a finite value the shortest round-tripping digits (see
/// [`shortest_decimal_digits`]) laid out in fixed or exponential notation by
/// the spec's thresholds.
#[must_use]
pub(crate) fn js_number_string(n: f64) -> alloc::string::String {
    let mut out = alloc::string::String::new();
    push_js_number(&mut out, n);
    out
}

/// Appends [`js_number_string`]`(n)` to `out`, without an intermediate string.
pub(crate) fn push_js_number(out: &mut alloc::string::String, n: f64) {
    let mut buf = [0u8; ryu::NUMBER_TEXT_MAX];
    let len = ryu::write_js_number(n, &mut buf);
    // The text is ASCII.
    out.push_str(core::str::from_utf8(&buf[..len]).unwrap_or_default());
}

/// The ECMAScript `Number::toString` digits of a finite `abs > 0`: the
/// digit string `s` (no trailing zeros) and the exponent `n` with
/// `abs = 0.s × 10^n`, `s` as short as possible and, among the shortest
/// candidates, the closest to the exact value, an exact tie going to the even
/// digit (the spec's note to step 5).
///
/// Rust's shortest formatter gives the minimal length but may break such a tie
/// toward the odd digit (`2**-25` → `…313e-8`, not `…312e-8`). Two equally
/// short candidates can only both round-trip at 16 or more digits (below that,
/// the digit spacing exceeds an ulp), so only those take the second,
/// correctly rounded (ties-to-even) rendering at the same length.
#[must_use]
pub(crate) fn shortest_decimal_digits(abs: f64) -> (alloc::string::String, i32) {
    let (d, e) = shortest_digits(abs);
    // Digits are ASCII.
    (
        core::str::from_utf8(d.as_bytes())
            .unwrap_or_default()
            .into(),
        e,
    )
}

/// The decimal digits of a [`shortest_digits`] result, held inline.
pub(crate) struct Digits {
    buf: [u8; 24],
    len: usize,
}

impl Digits {
    /// The digit bytes (ASCII `0`-`9`, no trailing zeros but for a lone `0`).
    #[must_use]
    pub(crate) fn as_bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }
}

/// A fixed-capacity `fmt::Write` sink, so a float can be rendered without an
/// allocation (overflow is a formatting error).
#[cfg(test)]
struct StackText {
    buf: [u8; 48],
    len: usize,
}

#[cfg(test)]
impl core::fmt::Write for StackText {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let end = self.len + s.len();
        if end > self.buf.len() {
            return Err(core::fmt::Error);
        }
        self.buf[self.len..end].copy_from_slice(s.as_bytes());
        self.len = end;
        Ok(())
    }
}

/// `abs` rendered by Rust's `{:e}` (`prec`: `None` shortest, `Some(p)`
/// correctly rounded to `p` fraction digits) as `(digits, exponent)`, see
/// [`sci_digits`]. `None` only if the text overflowed the sink (it cannot for
/// an `f64` at the precisions used here).
#[cfg(test)]
fn sci_render(abs: f64, prec: Option<usize>) -> Option<(Digits, i32)> {
    use core::fmt::Write;
    let mut t = StackText {
        buf: [0; 48],
        len: 0,
    };
    match prec {
        None => write!(t, "{abs:e}"),
        Some(p) => write!(t, "{abs:.p$e}"),
    }
    .ok()?;
    Some(sci_digits(&t.buf[..t.len]))
}

/// [`shortest_decimal_digits`] without allocating: the digits inline and the
/// exponent `n` with `abs = 0.digits × 10^n`.
#[must_use]
pub(crate) fn shortest_digits(abs: f64) -> (Digits, i32) {
    let (d, k, n) = ryu::digits_of(abs);
    let mut out = Digits {
        buf: [0; 24],
        len: k,
    };
    ryu::write_digits(d, &mut out.buf[..k]);
    (out, n)
}

/// The pre-[`ryu`] [`shortest_digits`] (exact 128-bit arithmetic where it
/// reaches, else Rust's formatter with a tie re-check): the oracle the
/// [`ryu`] tests compare against.
#[cfg(test)]
pub(crate) fn shortest_digits_reference(abs: f64) -> (Digits, i32) {
    if let Some(r) = shortest::shortest_digits_exact(abs) {
        return r;
    }
    shortest_digits_fmt(abs)
}

/// [`shortest_digits`] through Rust's float formatter (the general path, for
/// the magnitudes [`shortest::shortest_digits_exact`] does not cover).
#[cfg(test)]
fn shortest_digits_fmt(abs: f64) -> (Digits, i32) {
    let Some((mut digits, mut exp)) = sci_render(abs, None) else {
        let (d, e) = sci_digits(alloc::format!("{abs:e}").as_bytes());
        return (d, e + 1);
    };
    // The tie re-check is needed only when two equally short candidates can
    // exist (16+ digits) and `abs` lies exactly halfway between them. Such a
    // midpoint `(10d + 5) × 10^m` has at most 18 significant digits, so as
    // `M × 2^E` (M odd) either E ≥ 0 and abs < 10^40 (its factor 5^m divides M
    // < 2^53, so m ≤ 22), or E < 0 and 5^-E < 10^18, i.e. E ≥ -25: abs × 2^25
    // is an integer. Anything else cannot tie, which is nearly every number.
    let tie_possible = abs < 1e40 && {
        let x = abs * 33_554_432.0; // 2^25, exact
        x >= 9_007_199_254_740_992.0 || x == (x as u64) as f64
    };
    if digits.len >= 16
        && tie_possible
        && let Some((near, near_exp)) = sci_render(abs, Some(digits.len - 1))
        && near.as_bytes() != digits.as_bytes()
    {
        let mut t = alloc::string::String::with_capacity(32);
        t.push_str(core::str::from_utf8(near.as_bytes()).unwrap_or_default());
        t.push_str(&alloc::format!("e{}", near_exp - near.len as i32 + 1));
        if t.parse::<f64>().ok() == Some(abs) {
            (digits, exp) = (near, near_exp);
        }
    }
    (digits, exp + 1)
}

/// The significant digits (trailing zeros dropped) and the decimal exponent of
/// a Rust `{:e}` rendering such as `"2.5e-3"`.
#[cfg(test)]
fn sci_digits(s: &[u8]) -> (Digits, i32) {
    let split = s.iter().position(|&c| c == b'e').unwrap_or(s.len());
    let (mant, exp) = (&s[..split], s.get(split + 1..).unwrap_or(&[]));
    let mut d = Digits {
        buf: [0; 24],
        len: 0,
    };
    for &c in mant {
        if c.is_ascii_digit() && d.len < d.buf.len() {
            d.buf[d.len] = c;
            d.len += 1;
        }
    }
    while d.len > 1 && d.buf[d.len - 1] == b'0' {
        d.len -= 1;
    }
    let (neg, mag) = match exp.split_first() {
        Some((b'-', rest)) => (true, rest),
        _ => (false, exp),
    };
    let mut e: i32 = 0;
    for &c in mag {
        if c.is_ascii_digit() {
            e = e * 10 + i32::from(c - b'0');
        }
    }
    (d, if neg { -e } else { e })
}

/// The civil date `(year, month [1-12], day [1-31])` for a day count `z` since
/// the Unix epoch — Howard Hinnant's `civil_from_days` algorithm (pure integer
/// arithmetic, so `core`-clean).
#[must_use]
pub(crate) fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = (if z >= 0 { z } else { z - 146_096 }) / 146_097;
    let doe = z - era * 146_097; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32; // [1, 12]
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Days since the Unix epoch for a civil date (`y` full year, `m` in `1..=12`,
/// `d` day) — the inverse of [`civil_from_days`] (Howard Hinnant's algorithm).
#[must_use]
pub(crate) fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = (if y >= 0 { y } else { y - 399 }) / 400;
    let yoe = y - era * 400; // [0, 399]
    let m = m as i64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d as i64 - 1; // [0, 365]
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy; // [0, 146096]
    era * 146_097 + doe - 719_468
}

/// A run of exactly `n` ASCII digits, as an integer. `None` if the field has a
/// different length or holds a non-digit (so `"1e2"`/`"+1"`/`""` never sneak
/// through `str::parse`).
fn fixed_digits(s: &str, n: usize) -> Option<i64> {
    if s.len() != n || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

/// A date/time field of `n` digits (strict, the ECMAScript Date Time String
/// Format) or of `1..=n` digits (lenient, the non-ISO forms below).
fn field_digits(s: &str, n: usize, strict: bool) -> Option<i64> {
    if strict {
        return fixed_digits(s, n);
    }
    if s.is_empty() || s.len() > n || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

/// Splits a trailing timezone designator off a time component, returning the
/// remaining `HH:MM…` text and the offset in minutes east of UTC.
///
/// Strict (ECMAScript Date Time String Format) accepts only `Z`, `±HH:MM` and
/// the widely-supported `±HHMM`; the lenient non-ISO form additionally accepts a
/// one- or two-digit hour-only offset (`-07`, `+7`) and `±H:MM`.
fn split_time_offset(t: &str, strict: bool) -> Option<(&str, i64)> {
    if let Some(rest) = t.strip_suffix('Z') {
        return Some((rest, 0));
    }
    if !strict && let Some(rest) = t.strip_suffix('z') {
        return Some((rest, 0));
    }
    // The sign must not be the first character of the time component (a leading
    // `+`/`-` there is malformed, not an offset). `char_indices` yields valid
    // char-boundary byte indices, so the slices below never split a multi-byte
    // sequence on untrusted input.
    let Some(pos) = t
        .char_indices()
        .find(|&(i, c)| i > 0 && (c == '+' || c == '-'))
        .map(|(i, _)| i)
    else {
        return Some((t, 0));
    };
    let off = &t[pos..];
    let sign: i64 = if off.starts_with('-') { -1 } else { 1 };
    // The sign is a single ASCII byte, so `off[1..]` is a valid boundary.
    let body = &off[1..];
    let (oh, om): (i64, i64) = match body.split_once(':') {
        Some((a, b)) => (field_digits(a, 2, strict)?, fixed_digits(b, 2)?),
        // `HHMM` with no separator.
        None if body.len() == 4 => (fixed_digits(&body[..2], 2)?, fixed_digits(&body[2..], 2)?),
        // Hour-only (`-07`): non-ISO only.
        None if !strict => (field_digits(body, 2, false)?, 0),
        None => return None,
    };
    if oh > 23 || om > 59 {
        return None;
    }
    Some((&t[..pos], sign * (oh * 60 + om)))
}

/// Parses one date string, either as the strict ECMAScript **Date Time String
/// Format** (`±YYYYYY`/`YYYY`, `-MM`, `-DD`, `THH:MM[:SS[.sss]]`, `Z`/`±HH:MM`)
/// or — when `strict` is false — as the implementation-defined non-ISO variant
/// every major engine also accepts: the `T` is written as a space and the month,
/// day, hour, minute and second fields may be one *or* two digits, so
/// `"1997-3-8 1:1:1"` parses while `"1997-3-8T1:1:1"` (which claims to be ISO)
/// does not.
fn parse_date_time_string(s: &str, strict: bool) -> Option<f64> {
    let (date, time) = if strict {
        match s.split_once('T') {
            Some((d, t)) => (d, Some(t)),
            None => (s, None),
        }
    } else {
        // The non-ISO form is space-separated; a `T` here means the author asked
        // for the ISO grammar, which the strict pass already rejected.
        if s.contains('T') {
            return None;
        }
        match s.split_once(' ') {
            Some((d, t)) => (d, Some(t)),
            None => (s, None),
        }
    };
    // An expanded year has a leading sign and exactly six digits
    // (`+YYYYYY` / `-YYYYYY`); otherwise the year is exactly four digits.
    let (year_sign, date_body, year_len): (i64, &str, usize) =
        if let Some(rest) = date.strip_prefix('-') {
            (-1, rest, 6)
        } else if let Some(rest) = date.strip_prefix('+') {
            (1, rest, 6)
        } else {
            (1, date, 4)
        };
    let mut dp = date_body.split('-');
    let y_mag = fixed_digits(dp.next()?, year_len)?;
    // `-000000` (negative zero as an expanded year) is invalid per spec.
    if year_sign < 0 && y_mag == 0 {
        return None;
    }
    let y: i64 = year_sign * y_mag;
    // Month and day are optional: `YYYY` and `YYYY-MM` are valid ISO date forms
    // (defaulting the omitted fields to 1), per Date Time String Format.
    let mo = match dp.next() {
        Some(m) => field_digits(m, 2, strict)?,
        None => 1,
    };
    let d = match dp.next() {
        Some(day) => field_digits(day, 2, strict)?,
        None => 1,
    };
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || dp.next().is_some() {
        return None;
    }
    let mut ms: i64 = days_from_civil(y, mo as u32, d as u32) * 86_400_000;
    if let Some(t) = time {
        // A trailing timezone designator converts the wall-clock time to UTC. With
        // no designator the time is taken as UTC (this engine has no local
        // timezone).
        let (t, offset_min) = split_time_offset(t, strict)?;
        let (hms, frac) = match t.split_once('.') {
            Some((a, b)) => (a, Some(b)),
            None => (t, None),
        };
        let mut tp = hms.split(':');
        // Hours *and* minutes are both required — `"1997-03-08T11"` is not a
        // valid time component in either grammar.
        let h = field_digits(tp.next()?, 2, strict)?;
        let mi = field_digits(tp.next()?, 2, strict)?;
        let sec = match tp.next() {
            Some(x) => field_digits(x, 2, strict)?,
            // A fractional part only follows a seconds field.
            None if frac.is_some() => return None,
            None => 0,
        };
        if tp.next().is_some() {
            return None;
        }
        let mut milli = 0;
        if let Some(f) = frac {
            if f.is_empty() || !f.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            // Truncate to milliseconds, padding a short fraction on the right.
            let digits: alloc::string::String = f.chars().take(3).collect();
            milli = alloc::format!("{digits:0<3}").parse::<i64>().ok()?;
        }
        // `24:00:00.000` is the one hour-24 time the grammar allows.
        if mi > 59 || sec > 59 || h > 24 || (h == 24 && (mi | sec | milli) != 0) {
            return None;
        }
        ms += h * 3_600_000 + mi * 60_000 + sec * 1000 + milli;
        ms -= offset_min * 60_000;
    }
    Some(ms as f64)
}

/// Parses an ECMAScript Date Time String Format string (`YYYY-MM-DD`, optionally
/// `THH:MM[:SS[.sss]]` and a `Z`/`±HH:MM` designator) into milliseconds since the
/// epoch. Returns `None` for anything it cannot parse (the caller yields `NaN`).
#[must_use]
pub fn parse_iso_date(s: &str) -> Option<f64> {
    parse_date_time_string(s.trim_matches(crate::unicode::is_white_space), true)
}

/// Parses a date string for `Date.parse`/`new Date(string)`: the ISO-8601 form
/// first, then the space-separated non-ISO form other engines accept, then the
/// implementation-defined human-readable forms this engine emits (`toString` and
/// `toUTCString`, both UTC). Returns `None` on failure.
#[must_use]
pub fn parse_date_string(s: &str) -> Option<f64> {
    let s = s.trim_matches(crate::unicode::is_white_space);
    if let Some(ms) = parse_date_time_string(s, true) {
        return Some(ms);
    }
    if let Some(ms) = parse_date_time_string(s, false) {
        return Some(ms);
    }
    parse_human_date(s)
}

/// Swaps the entries for keys `a` and `b` in a handle-keyed map (either both
/// present, one present, or neither — the two keys exchange whatever value each
/// held). Helper for [`Realm::swap_cell_state`].
fn swap_map_entry<V>(map: &mut alloc::collections::BTreeMap<u64, V>, a: u64, b: u64) {
    let va = map.remove(&a);
    let vb = map.remove(&b);
    if let Some(v) = vb {
        map.insert(a, v);
    }
    if let Some(v) = va {
        map.insert(b, v);
    }
}

/// Swaps membership of keys `a` and `b` in a handle-keyed set. Helper for
/// [`Realm::swap_cell_state`].
fn swap_set_entry(set: &mut alloc::collections::BTreeSet<u64>, a: u64, b: u64) {
    let ha = set.contains(&a);
    let hb = set.contains(&b);
    if ha == hb {
        return;
    }
    // Exactly one held membership → move it to the other key.
    if ha {
        set.remove(&a);
        set.insert(b);
    } else {
        set.remove(&b);
        set.insert(a);
    }
}

/// Parses the human-readable date forms (implementation-defined fallbacks of
/// `Date.parse`, local time being UTC here):
/// - `"Thu, 01 Jan 1970 00:00:00 GMT"` (toUTCString)
/// - `"Thu Jan 01 1970 00:00:00 GMT+0100 (…)"` (toString — its offset applies)
/// - `"Thu Jan 01 1970"` (toDateString), `"Jan 1 1970"`, `"1 January 1970"`
/// - `"1970/01/01"` and `"01/01/1970"` (month first), with an optional time.
///
/// A weekday name is ignored, a parenthesized comment is skipped, and a
/// `GMT`/`UTC`/`Z` zone may carry a `±HHMM` or `±HH:MM` offset.
fn parse_human_date(s: &str) -> Option<f64> {
    const MONTHS: [&str; 12] = [
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ];
    const DAYS: [&str; 7] = ["sun", "mon", "tue", "wed", "thu", "fri", "sat"];
    // A name matches by its first three letters (`Mar`, `March`); a longer
    // token must also be a prefix of the full name, which is checked loosely by
    // requiring letters only.
    fn name_index(tok: &str, names: &[&str]) -> Option<usize> {
        let t = tok.to_ascii_lowercase();
        if t.len() < 3 || !t.bytes().all(|c| c.is_ascii_alphabetic()) {
            return None;
        }
        names.iter().position(|n| t.starts_with(n))
    }
    // Strip a trailing parenthesized comment (`(Central European Time)`).
    let s = match s.find('(') {
        Some(i)
            if s.trim_end_matches(crate::unicode::is_white_space)
                .ends_with(')') =>
        {
            &s[..i]
        }
        _ => s,
    };
    let toks: alloc::vec::Vec<&str> = s
        .split(|c: char| crate::unicode::is_white_space(c) || c == ',')
        .filter(|t| !t.is_empty())
        .collect();
    let mut month: Option<u32> = None;
    let mut nums: alloc::vec::Vec<&str> = alloc::vec::Vec::new();
    let mut time: Option<&str> = None;
    let mut offset_min: i64 = 0;
    let mut slash_date: Option<&str> = None;
    // `AM`/`PM` after the time (12-hour clock).
    let mut meridiem: Option<bool> = None;
    for tok in toks {
        if name_index(tok, &DAYS).is_some() && month.is_none() && nums.is_empty() {
            continue;
        }
        if time.is_some() && meridiem.is_none() {
            match tok.to_ascii_uppercase().as_str() {
                "AM" => {
                    meridiem = Some(false);
                    continue;
                }
                "PM" => {
                    meridiem = Some(true);
                    continue;
                }
                _ => {}
            }
        }
        if let Some(m) = name_index(tok, &MONTHS) {
            if month.is_some() {
                return None;
            }
            month = Some(m as u32 + 1);
            continue;
        }
        let upper = tok.to_ascii_uppercase();
        let zone = ["GMT", "UTC", "UT", "Z"]
            .iter()
            .find(|z| upper.starts_with(**z));
        // (A date without a time may name its zone too: `Jan 1, 2020 GMT`.)
        if let Some(z) = zone
            && (tok.len() == z.len() || matches!(tok.as_bytes()[z.len()], b'+' | b'-'))
        {
            let off = &tok[z.len()..];
            if !off.is_empty() {
                offset_min = parse_utc_offset(off)?;
            }
            continue;
        }
        if (tok.starts_with('+') || tok.starts_with('-')) && time.is_some() && tok.len() > 2 {
            offset_min = parse_utc_offset(tok)?;
            continue;
        }
        if tok.contains(':') {
            if time.is_some() {
                return None;
            }
            time = Some(tok);
            continue;
        }
        if tok.contains('/') {
            if slash_date.is_some() {
                return None;
            }
            slash_date = Some(tok);
            continue;
        }
        nums.push(tok);
    }
    let (year, mo, day) = if let Some(sd) = slash_date {
        if month.is_some() || !nums.is_empty() {
            return None;
        }
        let parts: alloc::vec::Vec<&str> = sd.split('/').collect();
        if parts.len() != 3 {
            return None;
        }
        // `YY/MM/DD` when the first field cannot be a month or a day (> 31),
        // else the month-first `MM/DD/YY`.
        let first = parts[0].parse::<i64>().ok()?;
        if first > 31 {
            (
                legacy_full_year(first),
                parts[1].parse::<u32>().ok()?,
                parts[2].parse::<u32>().ok()?,
            )
        } else {
            (
                legacy_full_year(parts[2].parse::<i64>().ok()?),
                parts[0].parse::<u32>().ok()?,
                parts[1].parse::<u32>().ok()?,
            )
        }
    } else {
        let mo = month?;
        if nums.len() != 2 {
            return None;
        }
        // The first number is the day, unless it cannot be one (> 31): then it
        // is the year and the second is the day.
        let a = nums[0].parse::<i64>().ok()?;
        let b = nums[1].parse::<i64>().ok()?;
        let (d, y) = if a > 31 { (b, a) } else { (a, b) };
        (legacy_full_year(y), mo, u32::try_from(d).ok()?)
    };
    if !(1..=12).contains(&mo) || !(1..=31).contains(&day) {
        return None;
    }
    let mut ms = days_from_civil(year, mo, day) * 86_400_000;
    if let Some(t) = time {
        let mut tp = t.split(':');
        let h: i64 = tp.next()?.parse().ok()?;
        let mi: i64 = tp.next()?.parse().ok()?;
        let (se, milli): (i64, i64) = match tp.next() {
            Some(sec) => match sec.split_once('.') {
                Some((a, f)) => {
                    let frac: alloc::string::String =
                        f.chars().chain("000".chars()).take(3).collect();
                    (a.parse().ok()?, frac.parse().ok()?)
                }
                None => (sec.parse().ok()?, 0),
            },
            None => (0, 0),
        };
        // A 12-hour clock: `12 AM` is midnight, `12 PM` noon.
        let h = match meridiem {
            Some(_) if !(1..=12).contains(&h) => return None,
            Some(pm) => h % 12 + if pm { 12 } else { 0 },
            None => h,
        };
        if tp.next().is_some()
            || h > 24
            || mi > 59
            || se > 59
            || (h == 24 && (mi | se | milli) != 0)
        {
            return None;
        }
        ms += h * 3_600_000 + mi * 60_000 + se * 1000 + milli;
    }
    Some((ms - offset_min * 60_000) as f64)
}

/// A legacy date's year: a two-digit value is in 1950..2049 (`49` is 2049,
/// `50` is 1950), as other engines read it; anything else is literal.
fn legacy_full_year(y: i64) -> i64 {
    match y {
        0..=49 => 2000 + y,
        50..=99 => 1900 + y,
        _ => y,
    }
}

/// A UTC offset `±HHMM`, `±HH:MM` or `±HH`, in minutes east of UTC.
fn parse_utc_offset(off: &str) -> Option<i64> {
    let (sign, digits) = match off.as_bytes().first()? {
        b'+' => (1, &off[1..]),
        b'-' => (-1, &off[1..]),
        _ => return None,
    };
    let digits: alloc::string::String = digits.chars().filter(|c| *c != ':').collect();
    if !digits.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let (h, m) = match digits.len() {
        1 | 2 => (digits.parse::<i64>().ok()?, 0),
        4 => (
            digits[..2].parse::<i64>().ok()?,
            digits[2..].parse::<i64>().ok()?,
        ),
        _ => return None,
    };
    if m > 59 {
        return None;
    }
    Some(sign * (h * 60 + m))
}

/// Renders a millisecond timestamp as an ISO-8601 UTC string.
pub(crate) fn date_to_iso(ms: f64) -> alloc::string::String {
    let total_ms = ms as i64;
    let day = total_ms.div_euclid(86_400_000);
    let tod = total_ms.rem_euclid(86_400_000); // [0, 86_400_000)
    let (y, mo, d) = civil_from_days(day);
    let (h, min, s, milli) = (
        tod / 3_600_000,
        (tod / 60_000) % 60,
        (tod / 1000) % 60,
        tod % 1000,
    );
    // Years outside 0..=9999 use the expanded `±YYYYYY` form (6 digits, signed);
    // otherwise the 4-digit form.
    let year = if (0..=9999).contains(&y) {
        alloc::format!("{y:04}")
    } else if y < 0 {
        alloc::format!("-{:06}", -y)
    } else {
        alloc::format!("+{y:06}")
    };
    alloc::format!("{year}-{mo:02}-{d:02}T{h:02}:{min:02}:{s:02}.{milli:03}Z")
}

/// Whether `s` is a valid ECMAScript `IdentifierName` (`ID_Start`/`ID_Continue`
/// from the pinned Unicode tables, plus `$`, `_`, ZWNJ and ZWJ; escapes are not
/// considered). An empty string is not a name.
fn is_identifier_name(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c == '$' || c == '_' || crate::unicode::is_id_start(c) => {}
        _ => return false,
    }
    chars.all(|c| matches!(c, '$' | '\u{200C}' | '\u{200D}') || crate::unicode::is_id_continue(c))
}

/// Whether `s` is the bracketed form a symbol-keyed method's `name` takes
/// (`"[Symbol.split]"`, `"[foo]"`): a `ComputedPropertyName` in the
/// `NativeFunction` grammar, which the `PropertyName` production allows verbatim
/// between the `function` keyword and the parameter list. The interior must be
/// non-empty and bracket-free so the rendered text stays unambiguous.
fn is_bracketed_property_name(s: &str) -> bool {
    let Some(inner) = s.strip_prefix('[').and_then(|r| r.strip_suffix(']')) else {
        return false;
    };
    !inner.is_empty() && !inner.contains('[') && !inner.contains(']')
}

/// Whether `s` may stand alone as the `PropertyName` of a `NativeFunction`.
fn is_native_name_segment(s: &str) -> bool {
    is_identifier_name(s) || is_bracketed_property_name(s)
}

/// The `name` segment to emit inside `function <seg>() { [native code] }` for a
/// function whose engine `name` is given (the engine retains no source text).
/// Returns the name — optionally keeping a `get `/`set ` accessor prefix — only
/// when it is a valid `PropertyName` (an `IdentifierName`, or the bracketed
/// `[Symbol.split]` form a well-known-symbol-keyed built-in carries); otherwise
/// the empty string, so the synthesized `toString` is always valid
/// `NativeFunction` syntax (a private-method name like `#f`, or one with
/// punctuation, cannot appear there).
pub(crate) fn native_fn_name_segment(name: &str) -> &str {
    if is_native_name_segment(name) {
        return name;
    }
    if let Some(rest) = name
        .strip_prefix("get ")
        .or_else(|| name.strip_prefix("set "))
        && is_native_name_segment(rest)
    {
        return name;
    }
    ""
}

/// Whether `key` is the storage key of a **private element** (`#x`).
///
/// Property keys are how the engine stores `[[PrivateElements]]`, so every rule
/// that must *not* apply to them tests for this. Private elements are not
/// ordinary properties: `Object.freeze(o)` does not stop `o.#x++`, and
/// extensibility does not gate an existing one.
///
/// A user-written key cannot collide — the leading NUL is exactly what makes the
/// internal namespace unreachable from JS source.
#[must_use]
pub fn is_private_key(key: &str) -> bool {
    key.as_bytes().starts_with(b"\0#")
}

/// Whether storage key `key` is an engine-internal slot rather than a JavaScript
/// property name.
///
/// # The storage-key namespace
///
/// Property keys are `&str` storage keys shared by two kinds of names:
///
/// - **internal** keys, minted only by the engine: a leading NUL followed by
///   anything but a second NUL (`"\0sym:<id>"` for a Symbol key,
///   `"\0#<name>@<scope>"` for a private element, `"\0prim"`, `"\0gbuf"`, …);
/// - **user** keys, the storage form of a JavaScript String key: the string
///   itself, except that one starting with NUL is *escaped* with one more
///   leading NUL ([`user_key`]), so it starts with `"\0\0"`.
///
/// Every place a JavaScript String becomes a property key goes through
/// [`user_key_wtf8`] (ToPropertyKey in the VM and the host via
/// [`Realm::string_key`] / [`Realm::display_key`], string-literal keys in the
/// parser, JSON.parse, Proxy trap results), and every place a stored key flows
/// back to JavaScript as a String goes through [`key_wtf8`] (via
/// [`Realm::key_string`] / [`Realm::key_value`]). So no user
/// string, whatever its bytes, can name an internal slot, and a user key that
/// starts with NUL enumerates and serializes like any other string key.
///
/// A JavaScript String holding a **lone surrogate** has no `&str` form, so its
/// key is *encoded* ([`user_key_wtf8`]): [`WTF_KEY_PREFIX`] (`"\0\u{1}"`)
/// followed by the text with each lone surrogate written as `U+0001` plus four
/// hex digits and each literal `U+0001` doubled. That is a third, user,
/// namespace: injective, never produced for a surrogate-free string (so every
/// string has exactly one key), and decoded back by [`key_wtf8`].
#[must_use]
#[inline]
pub fn is_internal_key(key: &str) -> bool {
    let b = key.as_bytes();
    b.first() == Some(&0) && !matches!(b.get(1), Some(&0 | &1))
}

/// The prefix of the storage key of a String that holds a lone surrogate (see
/// [`is_internal_key`]).
pub const WTF_KEY_PREFIX: &str = "\0\u{1}";

/// Whether storage key `key` is the encoded form of a String holding a lone
/// surrogate (see [`is_internal_key`]).
#[must_use]
#[inline]
pub fn is_wtf_key(key: &str) -> bool {
    key.as_bytes().starts_with(b"\0\x01")
}

/// The storage key of the JavaScript String whose WTF-8 bytes are `bytes`
/// (lossless: a lone surrogate keeps its identity, see [`is_internal_key`]).
/// Well-formed text, the common case, is [`user_key`] of it.
#[must_use]
#[inline]
pub fn user_key_wtf8(bytes: &[u8]) -> alloc::string::String {
    match core::str::from_utf8(bytes) {
        Ok(s) => user_key(s).into_owned(),
        Err(_) => encode_wtf_key(bytes),
    }
}

/// [`user_key_wtf8`] for an owned byte buffer (no copy for well-formed text).
#[must_use]
#[inline]
pub fn user_key_wtf8_owned(bytes: alloc::vec::Vec<u8>) -> alloc::string::String {
    match alloc::string::String::from_utf8(bytes) {
        Ok(s) => user_key_owned(s),
        Err(e) => encode_wtf_key(e.as_bytes()),
    }
}

#[cold]
fn encode_wtf_key(bytes: &[u8]) -> alloc::string::String {
    // The code points, with a surrogate pair stored as two separate 3-byte
    // forms joined back into its one astral character.
    let mut cps: Vec<u32> = Vec::with_capacity(bytes.len());
    let mut it = crate::wtf8::code_points(bytes).peekable();
    while let Some(cp) = it.next() {
        if (0xD800..0xDC00).contains(&cp)
            && let Some(&lo) = it.peek()
            && (0xDC00..0xE000).contains(&lo)
        {
            it.next();
            cps.push(0x1_0000 + ((cp - 0xD800) << 10) + (lo - 0xDC00));
        } else {
            cps.push(cp);
        }
    }
    if cps.iter().all(|&cp| char::from_u32(cp).is_some()) {
        let text: alloc::string::String = cps.iter().filter_map(|&cp| char::from_u32(cp)).collect();
        return user_key_owned(text);
    }
    let mut out = alloc::string::String::with_capacity(bytes.len() + 8);
    out.push_str(WTF_KEY_PREFIX);
    for cp in cps {
        match char::from_u32(cp) {
            Some('\u{1}') => out.push_str("\u{1}\u{1}"),
            Some(c) => out.push(c),
            None => {
                out.push('\u{1}');
                for shift in [12, 8, 4, 0] {
                    out.push(char::from_digit((cp >> shift) & 0xF, 16).unwrap_or('0'));
                }
            }
        }
    }
    out
}

/// The WTF-8 bytes of the JavaScript String a non-internal storage key names:
/// the lossless inverse of [`user_key_wtf8`] (for a key of either user form,
/// see [`is_internal_key`]). An internal key yields its own bytes.
#[must_use]
#[inline]
pub fn key_wtf8(key: &str) -> alloc::borrow::Cow<'_, [u8]> {
    if is_wtf_key(key) {
        alloc::borrow::Cow::Owned(decode_wtf_key(&key[WTF_KEY_PREFIX.len()..]))
    } else {
        alloc::borrow::Cow::Borrowed(key_text(key).as_bytes())
    }
}

#[cold]
fn decode_wtf_key(payload: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len());
    let mut chars = payload.chars();
    while let Some(c) = chars.next() {
        if c != '\u{1}' {
            let mut buf = [0u8; 4];
            out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
        } else if chars.clone().next() == Some('\u{1}') {
            chars.next();
            out.push(1);
        } else {
            let mut cp = 0u32;
            for _ in 0..4 {
                cp = cp * 16 + chars.next().and_then(|d| d.to_digit(16)).unwrap_or(0);
            }
            crate::wtf8::encode_code_point(cp, &mut out);
        }
    }
    out
}

/// The JavaScript String text of a non-internal storage key for a *message*
/// or other display: [`key_text`], with a lone surrogate shown as U+FFFD.
#[must_use]
pub fn key_display(key: &str) -> alloc::borrow::Cow<'_, str> {
    if is_wtf_key(key) {
        alloc::borrow::Cow::Owned(crate::wtf8::to_string_lossy(&key_wtf8(key)))
    } else {
        alloc::borrow::Cow::Borrowed(key_text(key))
    }
}

/// The storage key of JavaScript String key `s` (see [`is_internal_key`]): `s`
/// itself, or `s` with one more leading NUL when it starts with NUL.
#[must_use]
#[inline]
pub fn user_key(s: &str) -> alloc::borrow::Cow<'_, str> {
    if s.as_bytes().first() == Some(&0) {
        let mut k = alloc::string::String::with_capacity(s.len() + 1);
        k.push('\0');
        k.push_str(s);
        alloc::borrow::Cow::Owned(k)
    } else {
        alloc::borrow::Cow::Borrowed(s)
    }
}

/// [`user_key`] for an owned string (no copy unless it starts with NUL).
#[must_use]
#[inline]
pub fn user_key_owned(mut s: alloc::string::String) -> alloc::string::String {
    if s.as_bytes().first() == Some(&0) {
        s.insert(0, '\0');
    }
    s
}

/// The JavaScript String text of a non-internal storage key: the inverse of
/// [`user_key`] (an escaped `"\0\0…"` key loses its escape NUL; any other key
/// is its own text).
#[must_use]
#[inline]
pub fn key_text(key: &str) -> &str {
    if key.as_bytes().starts_with(b"\0\0") {
        &key[1..]
    } else {
        key
    }
}

/// A validated prototype-chain cache hit (see [`Realm::chain_cached_get`]).
#[derive(Clone, Copy, Debug)]
pub enum ChainHit {
    /// A data property's value.
    Data(NanBox),
    /// An accessor's `(getter, setter)`, and whether its holder is the receiver.
    Accessor(NanBox, NanBox, bool),
    /// No object on the chain has the key (the chain ends in null).
    Absent,
}

/// Whether `s`, which the caller has just parsed successfully as an unsigned
/// integer `i`, is that integer's canonical decimal form (`i.to_string() ==
/// s`): no leading `+` and no leading zero other than `"0"` itself. The same
/// test without formatting `i` into a fresh string.
#[inline]
#[must_use]
pub(crate) fn is_canonical_decimal(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty() && b[0] != b'+' && (b[0] != b'0' || b.len() == 1)
}

/// The index named by `k` if it is a canonical array-index key (`"0"` ..=
/// `"4294967294"`, no sign and no leading zero), else `None`.
#[must_use]
pub(crate) fn canonical_array_index(k: &str) -> Option<usize> {
    k.parse::<u32>()
        .ok()
        .filter(|&i| i != u32::MAX && is_canonical_decimal(k))
        .map(|i| i as usize)
}

/// The end of the run of tombstones in `entries` starting at `from`: the
/// position of the first live entry at or after it (or the length), as a
/// collection's dead-prefix mark (see `CollIndex::head`).
fn dead_prefix_end(entries: &[(NanBox, NanBox)], from: usize) -> u32 {
    let mut h = from;
    while entries.get(h).is_some_and(|e| e.0.is_hole()) {
        h += 1;
    }
    u32::try_from(h).unwrap_or(0)
}

/// Whether a minor collection roots only the function names registered
/// since the last collection (`Realm::vm_fn_meta_old`): unless
/// `KATAAN_GC_FNMETA_LOG=0`. Read once per process.
fn fn_meta_watermark() -> bool {
    #[cfg(feature = "std")]
    {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("KATAAN_GC_FNMETA_LOG").is_none_or(|v| v != "0"))
    }
    #[cfg(not(feature = "std"))]
    {
        true
    }
}

/// Whether a live Set/Map iterator steps on its lean path
/// (`Realm::collection_iter_advance_kv`, and the step's cached `next`
/// check, `Realm::coll_iter_next`): unless `KATAAN_JIT_COLLSTEP=0`. Read
/// once per process.
pub(crate) fn coll_step_lean_enabled() -> bool {
    #[cfg(feature = "std")]
    {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_COLLSTEP").is_none_or(|v| v != "0"))
    }
    #[cfg(not(feature = "std"))]
    {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An array without side-table state is one the side-table probes the
    /// compiled element paths used to make would also have let through.
    #[cfg(all(feature = "jit", jit_native))]
    #[test]
    fn side_free_arrays_pass_the_side_table_probes() {
        let mut realm = Realm::new();
        let n = |x: f64| NanBox::number(x);
        let plain = realm.new_array(alloc::vec![n(1.0), n(2.0)]);
        let named = realm.new_array(alloc::vec![n(1.0)]);
        realm.set_property(named, "foo", n(3.0));
        let frozen = realm.new_array(alloc::vec![n(1.0)]);
        realm.freeze_object(frozen);
        let sealed = realm.new_array(alloc::vec![n(1.0)]);
        realm.seal_object(sealed);
        let sparse = realm.new_array(alloc::vec![]);
        realm.set_array_length(sparse, realm.limits.max_array_len + 10);
        let acc = realm.new_array(alloc::vec![n(1.0)]);
        realm.define_accessor(acc, "0", NanBox::undefined(), NanBox::undefined());
        assert!(realm.array_is_side_free(plain));
        for h in [plain, named, frozen, sealed, sparse, acc] {
            if realm.array_is_side_free(h) {
                assert!(realm.jit_array_len_is_dense(h) && realm.jit_array_unrestricted(h));
            }
            if h != plain {
                assert!(!realm.array_is_side_free(h));
            }
        }
        let obj = realm.new_object();
        assert!(!realm.array_is_side_free(obj));
    }

    #[test]
    fn allocate_and_access_properties() {
        let mut realm = Realm::new();
        let obj = realm.new_object();
        realm.set_property(obj, "x", NanBox::number(1.0));
        realm.set_property(obj, "y", NanBox::number(2.0));
        assert_eq!(realm.get_property(obj, "x"), Some(NanBox::number(1.0)));
        assert_eq!(realm.get_property(obj, "y"), Some(NanBox::number(2.0)));
        assert_eq!(realm.get_property(obj, "z"), None);
        assert_eq!(realm.object_count(), 1);
    }

    #[test]
    fn objects_share_hidden_classes_across_the_realm() {
        let mut realm = Realm::new();
        let a = realm.new_object();
        let b = realm.new_object();
        realm.set_property(a, "p", NanBox::number(1.0));
        realm.set_property(b, "p", NanBox::number(9.0));
        // Same structure built from the realm's shared root → same shape.
        let sa = Rc::clone(realm.heap.get(a).unwrap().as_object().unwrap().shape());
        let sb = Rc::clone(realm.heap.get(b).unwrap().as_object().unwrap().shape());
        assert!(Rc::ptr_eq(&sa, &sb));
    }

    #[test]
    fn gc_reclaims_unreachable_objects_including_cycles() {
        let mut realm = Realm::new();
        // root -> a; b <-> c form an unreachable cycle.
        let root = realm.new_object();
        let a = realm.new_object();
        realm.set_property(root, "a", NanBox::handle(a.to_raw()));

        let b = realm.new_object();
        let c = realm.new_object();
        realm.set_property(b, "c", NanBox::handle(c.to_raw()));
        realm.set_property(c, "b", NanBox::handle(b.to_raw()));
        assert_eq!(realm.object_count(), 4);

        let stats = realm.collect(&[root]);
        assert_eq!(stats.marked, 2); // root + a
        assert!(realm.is_live(root) && realm.is_live(a));
        // Under `KATAAN_GC_VERIFY` swept objects are kept alive (to catch a
        // later use), so their reclamation is not observable.
        if realm.gc_verify() {
            return;
        }
        assert_eq!(stats.swept, 2); // the b<->c cycle
        assert!(!realm.is_live(b) && !realm.is_live(c));
        assert_eq!(realm.object_count(), 2);
    }

    #[test]
    fn stale_handle_access_is_safe() {
        let mut realm = Realm::new();
        let obj = realm.new_object();
        realm.set_property(obj, "x", NanBox::number(1.0));
        realm.collect(&[]); // frees obj (no roots)
        // (Under `KATAAN_GC_VERIFY` a swept object is kept alive and a use of
        // it counted: nothing to observe.)
        if realm.gc_verify() {
            return;
        }
        assert!(!realm.is_live(obj));
        assert_eq!(realm.get_property(obj, "x"), None);
        assert!(!realm.set_property(obj, "x", NanBox::number(2.0)));
    }

    #[test]
    fn interning_is_shared() {
        let mut realm = Realm::new();
        let a = realm.intern("length");
        let b = realm.intern("length");
        assert_eq!(a, b);
    }

    #[test]
    fn strings_and_arrays_are_heap_values() {
        let mut realm = Realm::new();
        let s = realm.new_string("hello");
        let arr = realm.new_array(alloc::vec![NanBox::number(1.0), NanBox::number(2.0)]);
        let obj = realm.new_object();
        assert_eq!(realm.string_value(s).as_deref(), Some("hello"));
        assert_eq!(realm.array_elements(arr).map(<[_]>::len), Some(2));
        assert_eq!(realm.type_of(s), Some("string"));
        assert_eq!(realm.type_of(arr), Some("object"));
        assert_eq!(realm.type_of(obj), Some("object"));
        // A property op on a string cell is rejected (not an object).
        assert!(!realm.set_property(s, "x", NanBox::number(1.0)));
        assert_eq!(realm.get_property(s, "x"), None);
    }

    #[test]
    fn add_numbers_and_concatenates_strings() {
        let mut realm = Realm::new();
        // number + number → numeric.
        let n = realm.add(NanBox::number(2.0), NanBox::number(3.0));
        assert_eq!(n.as_number(), Some(5.0));
        // string + number → concatenation (coerced).
        let hi = realm.new_string("count: ");
        let r = realm.add(NanBox::handle(hi.to_raw()), NanBox::number(42.0));
        assert_eq!(realm.to_display_string(r), "count: 42");
        // string + string.
        let a = realm.new_string("foo");
        let b = realm.new_string("bar");
        let ab = realm.add(NanBox::handle(a.to_raw()), NanBox::handle(b.to_raw()));
        assert_eq!(realm.to_display_string(ab), "foobar");
    }

    #[test]
    fn string_append_loop_builds_correctly() {
        // The `s += part` shape, now through ropes in the heap.
        let mut realm = Realm::new();
        let mut acc = NanBox::handle(realm.new_string("").to_raw());
        let mut expected = alloc::string::String::new();
        for i in 0..30 {
            let part = realm.new_string(&alloc::format!("{i},"));
            acc = realm.add(acc, NanBox::handle(part.to_raw()));
            expected.push_str(&alloc::format!("{i},"));
        }
        assert_eq!(realm.to_display_string(acc), expected);
    }

    #[test]
    fn to_display_string_covers_kinds() {
        let mut realm = Realm::new();
        assert_eq!(realm.to_display_string(NanBox::undefined()), "undefined");
        assert_eq!(realm.to_display_string(NanBox::null()), "null");
        assert_eq!(realm.to_display_string(NanBox::boolean(true)), "true");
        assert_eq!(realm.to_display_string(NanBox::number(3.5)), "3.5");
        let arr = realm.new_array(alloc::vec![
            NanBox::number(1.0),
            NanBox::number(2.0),
            NanBox::number(3.0),
        ]);
        assert_eq!(
            realm.to_display_string(NanBox::handle(arr.to_raw())),
            "1,2,3"
        );
        let obj = realm.new_object();
        assert_eq!(
            realm.to_display_string(NanBox::handle(obj.to_raw())),
            "[object Object]"
        );
    }

    #[test]
    fn strict_equals_strings_by_value_objects_by_identity() {
        let mut realm = Realm::new();
        // Primitives.
        assert!(realm.strict_equals(NanBox::number(1.0), NanBox::number(1.0)));
        assert!(!realm.strict_equals(NanBox::number(1.0), NanBox::null()));
        // Two distinct string allocations with equal content are ===.
        let a = realm.new_string("hello");
        let b = realm.new_string("hello");
        let c = realm.new_string("world");
        assert_ne!(a.to_raw(), b.to_raw()); // genuinely different cells
        assert!(realm.strict_equals(NanBox::handle(a.to_raw()), NanBox::handle(b.to_raw())));
        assert!(!realm.strict_equals(NanBox::handle(a.to_raw()), NanBox::handle(c.to_raw())));
        // Objects compare by identity.
        let o1 = realm.new_object();
        let o2 = realm.new_object();
        assert!(realm.strict_equals(NanBox::handle(o1.to_raw()), NanBox::handle(o1.to_raw())));
        assert!(!realm.strict_equals(NanBox::handle(o1.to_raw()), NanBox::handle(o2.to_raw())));
    }

    #[test]
    fn to_number_coerces() {
        let mut realm = Realm::new();
        assert_eq!(realm.to_number(NanBox::number(3.5)), 3.5);
        assert_eq!(realm.to_number(NanBox::boolean(true)), 1.0);
        assert_eq!(realm.to_number(NanBox::boolean(false)), 0.0);
        assert_eq!(realm.to_number(NanBox::null()), 0.0);
        assert!(realm.to_number(NanBox::undefined()).is_nan());
        let s = realm.new_string("  42  ");
        assert_eq!(realm.to_number(NanBox::handle(s.to_raw())), 42.0);
        let blank = realm.new_string("");
        assert_eq!(realm.to_number(NanBox::handle(blank.to_raw())), 0.0);
        let bad = realm.new_string("nope");
        assert!(realm.to_number(NanBox::handle(bad.to_raw())).is_nan());
    }

    #[test]
    fn relational_operators_on_numbers_and_strings() {
        let mut realm = Realm::new();
        let one = NanBox::number(1.0);
        let two = NanBox::number(2.0);
        assert_eq!(realm.less_than(one, two).as_boolean(), Some(true));
        assert_eq!(realm.less_than(two, one).as_boolean(), Some(false));
        assert_eq!(realm.greater_than(two, one).as_boolean(), Some(true));
        assert_eq!(realm.less_equal(two, two).as_boolean(), Some(true));
        assert_eq!(realm.greater_equal(two, two).as_boolean(), Some(true));
        // A NaN operand makes every comparison false.
        let nan = NanBox::number(f64::NAN);
        assert_eq!(realm.less_than(nan, one).as_boolean(), Some(false));
        assert_eq!(realm.greater_than(nan, one).as_boolean(), Some(false));
        // Two strings compare lexicographically: "10" < "9" (string order).
        let s10 = realm.new_string("10");
        let s9 = realm.new_string("9");
        assert_eq!(
            realm
                .less_than(NanBox::handle(s10.to_raw()), NanBox::handle(s9.to_raw()))
                .as_boolean(),
            Some(true)
        );
        // Mixed string/number coerces to numeric: 10 < "9" is false (9 < 10).
        assert_eq!(
            realm
                .less_than(NanBox::number(10.0), NanBox::handle(s9.to_raw()))
                .as_boolean(),
            Some(false)
        );
    }

    #[test]
    fn arithmetic_operators() {
        let realm = Realm::new();
        let n = NanBox::number;
        assert_eq!(realm.sub(n(5.0), n(3.0)).as_number(), Some(2.0));
        assert_eq!(realm.mul(n(4.0), n(2.5)).as_number(), Some(10.0));
        assert_eq!(realm.div(n(9.0), n(2.0)).as_number(), Some(4.5));
        assert_eq!(realm.rem(n(7.0), n(3.0)).as_number(), Some(1.0));
        assert_eq!(realm.rem(n(-7.0), n(3.0)).as_number(), Some(-1.0)); // sign of dividend
        assert_eq!(realm.neg(n(3.0)).as_number(), Some(-3.0));
        // Division by zero is ±Infinity.
        assert_eq!(realm.div(n(1.0), n(0.0)).as_number(), Some(f64::INFINITY));
        #[cfg(feature = "std")]
        assert_eq!(realm.pow(n(2.0), n(10.0)).as_number(), Some(1024.0));
    }

    #[test]
    fn abstract_equality_coerces() {
        let mut realm = Realm::new();
        let n = NanBox::number;
        // null == undefined, but not == 0.
        assert!(realm.loose_equals(NanBox::null(), NanBox::undefined()));
        assert!(!realm.loose_equals(NanBox::null(), n(0.0)));
        // number == string by numeric coercion.
        let s1 = NanBox::handle(realm.new_string("1").to_raw());
        assert!(realm.loose_equals(n(1.0), s1));
        // boolean coerces to number: true == 1, false == 0.
        assert!(realm.loose_equals(NanBox::boolean(true), n(1.0)));
        assert!(realm.loose_equals(NanBox::boolean(false), n(0.0)));
        assert!(!realm.loose_equals(NanBox::boolean(true), n(2.0)));
        // strings by value; objects by identity.
        let a = NanBox::handle(realm.new_string("x").to_raw());
        let b = NanBox::handle(realm.new_string("x").to_raw());
        assert!(realm.loose_equals(a, b));
        let o1 = NanBox::handle(realm.new_object().to_raw());
        assert!(!realm.loose_equals(o1, n(0.0))); // object != 0 (ToNumber→NaN)
    }

    #[test]
    fn typeof_and_logical_not() {
        let mut realm = Realm::new();
        assert_eq!(realm.type_of_value(NanBox::undefined()), "undefined");
        assert_eq!(realm.type_of_value(NanBox::null()), "object");
        assert_eq!(realm.type_of_value(NanBox::boolean(true)), "boolean");
        assert_eq!(realm.type_of_value(NanBox::number(1.0)), "number");
        let s = NanBox::handle(realm.new_string("hi").to_raw());
        assert_eq!(realm.type_of_value(s), "string");
        let o = NanBox::handle(realm.new_object().to_raw());
        assert_eq!(realm.type_of_value(o), "object");
        // ToBoolean-based negation.
        assert_eq!(
            realm.logical_not(NanBox::number(0.0)).as_boolean(),
            Some(true)
        );
        assert_eq!(
            realm.logical_not(NanBox::number(1.0)).as_boolean(),
            Some(false)
        );
        assert_eq!(realm.logical_not(s).as_boolean(), Some(false)); // objects truthy
    }

    #[cfg(feature = "std")]
    #[test]
    fn bitwise_operators() {
        let realm = Realm::new();
        let n = NanBox::number;
        assert_eq!(realm.bit_and(n(12.0), n(10.0)).as_number(), Some(8.0));
        assert_eq!(realm.bit_or(n(12.0), n(10.0)).as_number(), Some(14.0));
        assert_eq!(realm.bit_xor(n(12.0), n(10.0)).as_number(), Some(6.0));
        assert_eq!(realm.bit_not(n(0.0)).as_number(), Some(-1.0));
        assert_eq!(realm.shl(n(1.0), n(4.0)).as_number(), Some(16.0));
        assert_eq!(realm.shr(n(-8.0), n(1.0)).as_number(), Some(-4.0)); // sign-propagating
        assert_eq!(realm.ushr(n(-1.0), n(0.0)).as_number(), Some(4294967295.0)); // zero-fill
        // ToInt32 truncates fractional and wraps modulo 2^32.
        assert_eq!(realm.to_int32(n(3.9)), 3);
        assert_eq!(realm.to_int32(n(4294967297.0)), 1);
        assert_eq!(realm.to_int32(n(f64::NAN)), 0);
    }

    #[test]
    fn array_index_length_and_push() {
        let mut realm = Realm::new();
        let arr = realm.new_array(alloc::vec![NanBox::number(1.0), NanBox::number(2.0)]);
        assert_eq!(realm.array_length(arr), Some(2));
        assert_eq!(realm.get_element(arr, 0).as_number(), Some(1.0));
        assert_eq!(realm.get_element(arr, 1).as_number(), Some(2.0));
        // Out of range reads undefined.
        assert!(realm.get_element(arr, 5).is_undefined());
        // Setting past the end grows with holes.
        assert!(realm.set_element(arr, 4, NanBox::number(9.0)));
        assert_eq!(realm.array_length(arr), Some(5));
        assert!(realm.get_element(arr, 3).is_undefined()); // a hole
        assert_eq!(realm.get_element(arr, 4).as_number(), Some(9.0));
        // Push returns the new length.
        assert_eq!(realm.array_push(arr, NanBox::number(7.0)), Some(6));
        assert_eq!(realm.get_element(arr, 5).as_number(), Some(7.0));
        // join renders the array (holes empty).
        assert_eq!(
            realm.to_display_string(NanBox::handle(arr.to_raw())),
            "1,2,,,9,7"
        );
        // Array ops on a non-array are rejected.
        let obj = realm.new_object();
        assert_eq!(realm.array_length(obj), None);
        assert!(!realm.set_element(obj, 0, NanBox::number(1.0)));
    }

    #[test]
    fn gc_keeps_a_mixed_object_array_string_graph() {
        let mut realm = Realm::new();
        // obj.name -> string; obj.items -> array; array[0] -> obj (a cycle).
        let obj = realm.new_object();
        let name = realm.new_string("widget");
        let items = realm.new_array(alloc::vec![NanBox::handle(obj.to_raw())]);
        realm.set_property(obj, "name", NanBox::handle(name.to_raw()));
        realm.set_property(obj, "items", NanBox::handle(items.to_raw()));
        let _unreachable = realm.new_string("garbage");
        assert_eq!(realm.object_count(), 4);

        let stats = realm.collect(&[obj]);
        assert_eq!(stats.marked, 3); // obj, name, items (cycle obj<-items kept)
        assert_eq!(stats.swept, 1); // the unreachable string
        assert!(realm.is_live(obj) && realm.is_live(name) && realm.is_live(items));
        assert_eq!(realm.string_value(name).as_deref(), Some("widget"));
    }

    #[test]
    fn compaction_defragments_and_fixes_up_the_object_graph() {
        let mut realm = Realm::new();
        // obj.name -> string; obj.items -> array; array[0] -> obj (a cycle),
        // with unreachable garbage interleaved to create gaps.
        let _g0 = realm.new_string("garbage0");
        let obj = realm.new_object();
        let name = realm.new_string("widget");
        let _g1 = realm.new_object();
        let items = realm.new_array(alloc::vec![NanBox::handle(obj.to_raw())]);
        realm.set_property(obj, "name", NanBox::handle(name.to_raw()));
        realm.set_property(obj, "items", NanBox::handle(items.to_raw()));
        assert_eq!(realm.object_count(), 5);

        let mut roots = [obj];
        let stats = realm.compact(&mut roots);
        assert_eq!(stats.marked, 3); // obj, name, items
        assert_eq!(stats.swept, 2); // the two garbage objects
        assert_eq!(realm.object_count(), 3); // slot table defragmented

        // The root was rewritten; the whole graph resolves through new handles.
        let obj2 = roots[0];
        let name2 = realm.get_property(obj2, "name").unwrap();
        assert_eq!(
            realm
                .string_value(Handle::from_raw(name2.as_handle().unwrap()))
                .as_deref(),
            Some("widget")
        );
        let items2 = realm.get_property(obj2, "items").unwrap();
        let arr = Handle::from_raw(items2.as_handle().unwrap());
        // array[0] still points back at the (relocated) object — the cycle held.
        assert_eq!(realm.get_element(arr, 0).as_handle(), Some(obj2.to_raw()));
    }

    #[test]
    fn compaction_preserves_typed_array_view_aliasing() {
        let mut realm = Realm::new();
        // A byte-backed buffer and a Uint8 view over it, with garbage interleaved before
        // them so compaction actually relocates their slots.
        let _g0 = realm.new_string("garbage0");
        let bytes = realm.new_bytes(alloc::vec![0u8; 4]);
        let abuf = realm.new_object();
        let view = realm.new_typed_array(bytes, abuf, 0, 4, 1); // kind 1 = Uint8

        let mut roots = [bytes, view, abuf];
        realm.compact(&mut roots);
        let (bytes2, view2, abuf2) = (roots[0], roots[1], roots[2]);
        // The slots moved (garbage created gaps), so the raw handles changed.
        assert_ne!(bytes2.to_raw(), bytes.to_raw());

        // The view's intrinsic buffer link was forwarded with the cell, so a write to
        // the relocated buffer is still visible through the relocated view.
        realm.plain_bytes_at_mut(bytes2).unwrap()[1] = 200;
        assert_eq!(realm.get_element(view2, 1).as_number(), Some(200.0));
        assert_eq!(realm.typed_buffer(view2), Some(bytes2));
        // The `[[ViewedArrayBuffer]]` object link was forwarded too.
        assert_eq!(realm.typed_array_object(view2), Some(abuf2));
    }

    #[test]
    fn typed_array_view_aliases_shared_bytes() {
        let mut realm = Realm::new();
        let buf = realm.new_bytes(alloc::vec![0u8; 8]);
        let abuf = realm.new_object();
        let u8v = realm.new_typed_array(buf, abuf, 0, 8, 1); // Uint8
        let f64v = realm.new_typed_array(buf, abuf, 0, 1, 8); // Float64
        // A write through one view is decoded by the sibling (intrinsic aliasing).
        realm.typed_set(u8v, 0, NanBox::number(255.0));
        assert_eq!(realm.get_element(u8v, 0).as_number(), Some(255.0));
        // Float64 over the same first byte sees the raw bytes change.
        assert_ne!(realm.get_element(f64v, 0).as_number(), Some(0.0));
        // resize_buffer grows the bytes. Only an auto-length-tracking view
        // re-spans the resized buffer; a fixed-length view keeps its length.
        realm.mark_length_tracking(u8v);
        realm.resize_buffer(buf, 16);
        assert_eq!(realm.typed_len(u8v), Some(16), "tracking view re-spans");
        // The fixed-length Float64 view keeps its declared length of 1 (and is in
        // bounds, since the buffer grew).
        assert_eq!(
            realm.typed_len(f64v),
            Some(1),
            "fixed view keeps its length"
        );
    }

    #[test]
    fn compaction_relocates_array_flag_tables() {
        let mut realm = Realm::new();
        // A frozen array (recorded in the handle-keyed `frozen_arrays` set), with garbage
        // before it to force slot relocation.
        let _g = realm.new_string("garbage");
        let arr = realm.new_array(alloc::vec![NanBox::number(1.0)]);
        realm.freeze_object(arr);

        let mut roots = [arr];
        realm.compact(&mut roots);
        let arr2 = roots[0];
        assert_ne!(arr2.to_raw(), arr.to_raw(), "slot relocated");

        // The frozen flag followed the array to its new handle.
        assert!(
            realm.is_frozen(arr2),
            "frozen flag survived compaction via relocation"
        );
        assert!(
            !realm.is_frozen(arr),
            "the stale handle is no longer flagged"
        );
    }

    /// An array's element fast path reads past named properties, but not
    /// past an index marker in its auxiliary object (`note_aux_key`): its
    /// side bit follows every writer that adds one, survives an element
    /// replacement and a compaction, and stays clear for keys that only
    /// look like a marker.
    #[test]
    fn array_index_markers_set_the_side_bit() {
        let mut realm = Realm::new();
        let one = NanBox::number(1.0);
        let named = realm.new_array(alloc::vec![one, NanBox::number(2.0)]);
        realm.set_property(named, "tag", one);
        realm.set_hidden_property(named, "\u{0}primtype", one);
        realm.define_accessor(named, "acc", NanBox::undefined(), NanBox::undefined());
        assert_eq!(realm.plain_array_get(named, 1.0), Some(NanBox::number(2.0)));
        assert_eq!(realm.plain_array_get(named, 0.5), None);
        assert_eq!(realm.plain_array_get(named, -1.0), None);
        assert_eq!(realm.plain_array_get(named, f64::NAN), None);
        assert_eq!(realm.plain_array_get(named, 4_294_967_296.0), None);
        assert_eq!(realm.string_object_len(named), None);
        let marked = |realm: &mut Realm, f: &dyn Fn(&mut Realm, Handle)| {
            let a = realm.new_array(alloc::vec![one]);
            f(realm, a);
            a
        };
        let by_set = marked(&mut realm, &|r, a| {
            r.set_property(a, crate::shape::PRIM_WRAP_KEY, NanBox::number(0.0));
        });
        let by_hidden = marked(&mut realm, &|r, a| {
            r.set_hidden_property(a, ARGS_CELLS, NanBox::boolean(true));
        });
        let by_force = marked(&mut realm, &|r, a| {
            r.force_set_property(a, ARGS_CELLS, NanBox::boolean(true));
        });
        let by_bulk = marked(&mut realm, &|r, a| {
            r.define_hidden_data_bulk(a, &[("x", one), (crate::shape::PRIM_WRAP_KEY, one)]);
        });
        let by_accessor = marked(&mut realm, &|r, a| {
            r.define_accessor(a, ARGS_CELLS, NanBox::undefined(), NanBox::undefined());
        });
        let by_init = marked(&mut realm, &|r, a| {
            let mut ic = crate::ic::PropertyCache::default();
            r.init_aux_data_cached(a, ARGS_CELLS, one, &mut ic);
        });
        let exotic = marked(&mut realm, &|r, a| r.mark_host_exotic(a));
        let all = [
            by_set,
            by_hidden,
            by_force,
            by_bulk,
            by_accessor,
            by_init,
            exotic,
        ];
        for &a in &all {
            assert_eq!(realm.plain_array_get(a, 0.0), None, "{a:?}");
        }
        // The bits describe the array, not its elements.
        realm.array_set_all(by_set, alloc::vec![one, one]);
        assert_eq!(realm.plain_array_get(by_set, 1.0), None);
        // A restore fills the auxiliary object directly; the refresh finds
        // a marker (and leaves an array without one alone).
        let restored = realm.new_array(alloc::vec![one]);
        let aux = realm.snap_props_target(restored).expect("aux");
        realm.snap_put_data(aux, ARGS_CELLS, one, true, false, false);
        let unmarked = realm.new_array(alloc::vec![one]);
        realm.set_property(unmarked, "k", one);
        realm.refresh_array_host_indices(restored);
        realm.refresh_array_host_indices(unmarked);
        assert_eq!(realm.plain_array_get(restored, 0.0), None);
        assert_eq!(realm.plain_array_get(unmarked, 0.0), Some(one));
        // The bit moves with its cell.
        let _g = realm.new_string("garbage");
        let mut roots = [named, by_hidden];
        realm.compact(&mut roots);
        assert_eq!(
            realm.plain_array_get(roots[0], 1.0),
            Some(NanBox::number(2.0))
        );
        assert_eq!(realm.plain_array_get(roots[1], 0.0), None);
        assert_eq!(realm.get_property(roots[0], "tag"), Some(one));
    }

    /// The aux-link table holds only arrays that are not host-exotic, each
    /// linked to its own auxiliary object; a collection, a compaction and a
    /// cell swap empty what they could make stale, and a read relinks.
    #[test]
    fn aux_links_follow_their_arrays() {
        let mut realm = Realm::new();
        let one = NanBox::number(1.0);
        let arr = realm.new_array(alloc::vec![one]);
        realm.set_property(arr, "k", one);
        let aux = *realm.aux_props.get(&arr.to_raw()).expect("aux");
        assert_eq!(realm.aux_link_of(arr), Some(aux));
        // Only arrays: a function's or a RegExp's named properties are not.
        let f = realm.new_native(0);
        realm.set_property(f, "k", one);
        assert_eq!(realm.aux_link_of(f), None);
        let exotic = realm.new_array(alloc::vec![one]);
        realm.mark_host_exotic(exotic);
        realm.set_property(exotic, "k", one);
        assert_eq!(realm.aux_link_of(exotic), None);
        let mut ic = crate::ic::PropertyCache::default();
        assert_eq!(realm.array_named_data(exotic, "k", &mut ic), None);
        assert_eq!(realm.array_named_data(arr, "k", &mut ic), Some(one));
        assert_eq!(realm.array_named_data(arr, "length", &mut ic), None);
        assert_eq!(realm.array_named_data(arr, "0", &mut ic), None);
        // A swap empties the two cells' entries; a read links again.
        let other = realm.new_array(alloc::vec![]);
        realm.swap_cell_state(arr, other);
        assert_eq!(realm.aux_link_of(arr), None);
        assert_eq!(realm.aux_link_of(other), None);
        realm.relink_aux(other);
        assert_eq!(realm.aux_link_of(other), Some(aux));
        assert_eq!(realm.array_named_data(other, "k", &mut ic), Some(one));
        // A collection empties the table.
        realm.collect(&[other]);
        assert_eq!(realm.aux_link_of(other), None);
        realm.relink_aux(other);
        assert_eq!(realm.aux_link_of(other), Some(aux));
        // So does a compaction, whose moved array relinks to its moved
        // object.
        let _g = realm.new_string("garbage");
        let mut roots = [other];
        realm.compact(&mut roots);
        assert_eq!(realm.aux_link_of(roots[0]), None);
        realm.relink_aux(roots[0]);
        let moved = *realm.aux_props.get(&roots[0].to_raw()).expect("aux");
        assert_eq!(realm.aux_link_of(roots[0]), Some(moved));
        assert_eq!(realm.array_named_data(roots[0], "k", &mut ic), Some(one));
    }

    #[test]
    fn compaction_roots_and_relocates_aux_properties() {
        let mut realm = Realm::new();
        // A named property on an *array* cell is stored in the handle-keyed `aux_props` table,
        // whose value object is reachable only through that table — so the collector must root
        // it and compaction must forward both the cell key and the aux-object value.
        let _g = realm.new_string("garbage");
        let arr = realm.new_array(alloc::vec![NanBox::number(1.0)]);
        let tag = realm.new_string("tag");
        realm.set_property(arr, "label", NanBox::handle(tag.to_raw()));

        let mut roots = [arr, tag];
        realm.compact(&mut roots);
        let arr2 = roots[0];
        assert_ne!(arr2.to_raw(), arr.to_raw(), "slot relocated");

        let label = realm
            .get_property(arr2, "label")
            .expect("aux property survived compaction (rooted + relocated)");
        assert_eq!(
            realm
                .string_value(Handle::from_raw(label.as_handle().unwrap()))
                .as_deref(),
            Some("tag"),
        );
    }

    /// A fresh realm whose default `[[Prototype]]` is set, and a closure in
    /// it owing its `prototype`.
    fn realm_with_owing_closure() -> (Realm, Handle) {
        let mut realm = Realm::new();
        let op = realm.new_object();
        realm.set_default_object_proto(op);
        let f = realm.new_vm_function(1, Vec::new());
        assert!(realm.defer_vm_fn_prototype(f));
        (realm, f)
    }

    #[test]
    fn an_owing_closure_reads_as_materialized_and_materializes_once() {
        let (mut realm, f) = realm_with_owing_closure();
        assert!(realm.fn_owes_proto(f) && !realm.has_aux_object(f));
        // Every reader sees the owed properties: keys, attributes, marker.
        assert!(realm.has_own(f, "prototype"));
        assert!(realm.property_is_non_configurable(f, "prototype"));
        assert!(!realm.property_is_enumerable(f, "prototype"));
        assert_eq!(realm.own_property_names(f).unwrap(), ["prototype"]);
        assert!(realm.aux_named_keys(f).is_empty());
        assert!(realm.is_extensible(f) && !realm.is_frozen(f) && !realm.is_sealed(f));
        assert_eq!(
            realm
                .get_property(f, crate::nbvm::VM_CTOR)
                .map(NanBox::to_bits),
            Some(NanBox::boolean(true).to_bits())
        );
        // Made once, then stable.
        realm.materialize_fn_proto(f);
        assert!(!realm.fn_owes_proto(f) && realm.has_aux_object(f));
        let p = realm.get_property(f, "prototype").unwrap();
        let ph = Handle::from_raw(p.as_handle().unwrap());
        assert_eq!(
            realm.get_property(ph, "constructor").map(NanBox::to_bits),
            Some(NanBox::handle(f.to_raw()).to_bits())
        );
        realm.materialize_fn_proto(f);
        realm.materialize_owed_fn_protos();
        assert_eq!(
            realm.get_property(f, "prototype").map(NanBox::to_bits),
            Some(p.to_bits())
        );
        assert_eq!(realm.own_property_names(f).unwrap(), ["prototype"]);
        assert!(realm.property_is_non_configurable(f, "prototype"));
    }

    #[test]
    fn a_change_to_an_owing_closure_materializes_it_first() {
        let (mut realm, f) = realm_with_owing_closure();
        realm.set_property(f, "x", NanBox::number(1.0));
        assert!(!realm.fn_owes_proto(f));
        assert_eq!(realm.own_property_names(f).unwrap(), ["prototype", "x"]);
        assert!(realm.get_property(f, "prototype").is_some());
        // Deleting the non-configurable `prototype` fails.
        let (mut realm, g) = realm_with_owing_closure();
        assert!(!realm.delete_property(g, "prototype"));
        assert!(realm.has_own(g, "prototype") && !realm.fn_owes_proto(g));
        // Freezing writes the owed properties out, then freezes them.
        let (mut realm, h) = realm_with_owing_closure();
        realm.freeze_object(h);
        assert!(realm.is_frozen(h) && realm.property_is_readonly(h, "prototype"));
        // Handing the realm over materializes every owing closure.
        let (mut realm, k) = realm_with_owing_closure();
        let k2 = realm.new_vm_function(1, Vec::new());
        assert!(realm.defer_vm_fn_prototype(k2));
        realm.materialize_owed_fn_protos();
        assert!(!realm.has_owed_fn_protos());
        for c in [k, k2] {
            assert!(!realm.fn_owes_proto(c) && realm.get_property(c, "prototype").is_some());
        }
    }

    #[test]
    fn collections_drop_dead_owing_closures_and_move_live_ones() {
        // Minor: the dead one leaves the list, the live one keeps owing.
        let (mut realm, live) = realm_with_owing_closure();
        let dead = realm.new_vm_function(1, Vec::new());
        assert!(realm.defer_vm_fn_prototype(dead));
        realm.collect_minor(&[live]);
        assert_eq!(realm.owed_fn_protos, [live.to_raw()]);
        assert!(realm.fn_owes_proto(live));
        // Full: likewise.
        let (mut realm, live) = realm_with_owing_closure();
        let dead = realm.new_vm_function(1, Vec::new());
        assert!(realm.defer_vm_fn_prototype(dead));
        realm.collect(&[live]);
        assert_eq!(realm.owed_fn_protos, [live.to_raw()]);
        // Compaction moves the live one's entry with it.
        let (mut realm, _dead) = realm_with_owing_closure();
        let f = realm.new_vm_function(1, Vec::new());
        assert!(realm.defer_vm_fn_prototype(f));
        let mut roots = [f];
        realm.compact(&mut roots);
        let f2 = roots[0];
        assert_ne!(f2.to_raw(), f.to_raw(), "slot relocated");
        assert_eq!(realm.owed_fn_protos, [f2.to_raw()]);
        assert!(realm.fn_owes_proto(f2));
        realm.materialize_owed_fn_protos();
        assert!(realm.get_property(f2, "prototype").is_some());
    }

    #[test]
    fn native_proto_overrides_stay_roots_of_minor_collections() {
        // Allocates until the pressure trigger runs a collection.
        fn collect_once(realm: &mut Realm, roots: &[Handle]) {
            for _ in 0..1_000_000 {
                realm.new_object();
                if realm.maybe_collect(roots).is_some() {
                    return;
                }
            }
            panic!("no collection ran");
        }
        let mut realm = Realm::new();
        let a = realm.new_native(1);
        let pa = realm.new_object();
        realm.set_native_proto(a, pa);
        collect_once(&mut realm, &[a]);
        // `pa` survived as a root (and is old now); a later override with a
        // young prototype, and a replaced one, are roots of the next.
        let b = realm.new_native(1);
        let pb = realm.new_object();
        realm.set_native_proto(b, pb);
        let pa2 = realm.new_object();
        realm.set_native_proto(a, pa2);
        collect_once(&mut realm, &[a, b]);
        collect_once(&mut realm, &[a, b]);
        assert_eq!(realm.object_proto(a), Some(pa2));
        assert_eq!(realm.object_proto(b), Some(pb));
        assert!(realm.heap.is_live(pb) && realm.heap.is_live(pa2));
    }

    #[test]
    fn minor_collections_prune_only_the_young_owing_closures() {
        // `old` survives a minor collection; `young` is made after it.
        let (mut realm, old) = realm_with_owing_closure();
        realm.collect_minor(&[old]);
        let young = realm.new_vm_function(1, Vec::new());
        assert!(realm.defer_vm_fn_prototype(young));
        let kept = realm.new_vm_function(1, Vec::new());
        assert!(realm.defer_vm_fn_prototype(kept));
        // Unrooted, `old` is not freed by a minor collection (and keeps its
        // entry); the dead young one leaves, the rooted one stays.
        realm.collect_minor(&[kept]);
        assert_eq!(realm.owed_fn_protos, [old.to_raw(), kept.to_raw()]);
        assert!(realm.fn_owes_proto(old) && realm.fn_owes_proto(kept));
        // A full collection frees `old`, and its entry goes with it.
        realm.collect(&[kept]);
        assert_eq!(realm.owed_fn_protos, [kept.to_raw()]);
        // After a compaction (which keeps ages) the whole list is checked.
        let mut roots = [kept];
        realm.compact(&mut roots);
        let k2 = roots[0];
        let dead = realm.new_vm_function(1, Vec::new());
        assert!(realm.defer_vm_fn_prototype(dead));
        realm.collect_minor(&[k2]);
        assert_eq!(realm.owed_fn_protos, [k2.to_raw()]);
        // Materializing empties the list; a later minor collection checks
        // what is appended from the start.
        realm.materialize_owed_fn_protos();
        let again = realm.new_vm_function(1, Vec::new());
        assert!(realm.defer_vm_fn_prototype(again));
        realm.collect_minor(&[]);
        assert!(realm.owed_fn_protos.is_empty());
    }

    #[test]
    fn native_state_finalized_on_collection_and_relocated() {
        use alloc::rc::Rc;
        use core::cell::Cell;
        // A guard whose Drop bumps a shared counter — stands in for a native
        // resource freed by its finalizer.
        struct Guard(Rc<Cell<u32>>);
        impl Drop for Guard {
            fn drop(&mut self) {
                self.0.set(self.0.get() + 1);
            }
        }
        let dropped = Rc::new(Cell::new(0u32));
        let mut realm = Realm::new();

        // A live object keeps its state across a full GC and reads it back.
        let live = realm.new_object();
        realm.set_native_state(live, alloc::boxed::Box::new(Guard(dropped.clone())));
        realm.collect(&[live]);
        assert!(realm.native_state::<Guard>(live).is_some());
        assert_eq!(dropped.get(), 0, "not finalized while reachable");

        // A dead object (reachable only via native_state, which is weak) is
        // collected, dropping its state — the finalizer runs.
        let dead = realm.new_object();
        realm.set_native_state(dead, alloc::boxed::Box::new(Guard(dropped.clone())));
        realm.collect(&[live]);
        assert_eq!(dropped.get(), 1, "finalizer ran on collection");
        assert!(realm.native_state::<Guard>(dead).is_none(), "entry pruned");

        // Compaction relocates the owning object and forwards the state key.
        let mut roots = [live];
        realm.compact(&mut roots);
        assert!(
            realm.native_state::<Guard>(roots[0]).is_some(),
            "state follows relocated key",
        );
    }

    #[test]
    fn compaction_roots_and_relocates_persistent_handles() {
        let mut realm = Realm::new();
        // A persisted object is reachable ONLY through the `host_persistent` table
        // (not the explicit roots), so the collector must root it and compaction
        // must forward it. Unrooted garbage before it forces relocation.
        let _garbage = realm.new_string("garbage");
        let obj = realm.new_object();
        let tag = realm.new_string("kept");
        realm.set_property(obj, "v", NanBox::handle(tag.to_raw()));
        let idx = realm.persist(NanBox::handle(obj.to_raw()));

        // Compact with NO explicit roots: only the persistent side table keeps `obj`
        // (and, transitively, `tag`) alive.
        let mut roots: [Handle; 0] = [];
        realm.compact(&mut roots);

        let obj2 = realm
            .persistent(idx)
            .expect("persistent survived compaction");
        let h2 = Handle::from_raw(obj2.as_handle().unwrap());
        assert_ne!(obj2.as_handle().unwrap(), obj.to_raw(), "handle relocated");
        let v = realm
            .get_property(h2, "v")
            .expect("transitive value survived");
        assert_eq!(
            realm
                .string_value(Handle::from_raw(v.as_handle().unwrap()))
                .as_deref(),
            Some("kept"),
        );

        // A primitive persists too (stored inline, no rooting needed).
        let pidx = realm.persist(NanBox::number(42.0));
        assert_eq!(
            realm.persistent(pidx).and_then(|n| n.as_number()),
            Some(42.0)
        );

        // Release frees the slot and drops the root; the index reads `None`.
        realm.release_persistent(idx);
        assert!(realm.persistent(idx).is_none());
    }

    #[test]
    fn interleaved_incremental_barrier_keeps_a_mid_cycle_store() {
        let mut realm = Realm::new();
        let root = realm.new_object();

        // Start an interleaved cycle and mark the root fully (it has no edges
        // yet, so marking completes with `root` black).
        realm.incremental_start(&[root]);
        while !realm.incremental_step(1) {}

        // Mid-cycle, the mutator allocates a new object (white) and stores it on
        // the already-black root. The integrated write barrier shades it.
        let child = realm.new_object();
        realm.set_property(root, "child", NanBox::handle(child.to_raw()));

        // Drain the re-greyed work, then finish.
        while !realm.incremental_step(4) {}
        let stats = realm.incremental_finish();

        assert_eq!(stats.swept, 0, "the barrier-shaded child must survive");
        assert!(realm.is_live(root) && realm.is_live(child));
    }

    #[test]
    fn incremental_collection_matches_full_over_an_object_graph() {
        let mut realm = Realm::new();
        let obj = realm.new_object();
        let name = realm.new_string("widget");
        let items = realm.new_array(alloc::vec![NanBox::handle(obj.to_raw())]);
        realm.set_property(obj, "name", NanBox::handle(name.to_raw()));
        realm.set_property(obj, "items", NanBox::handle(items.to_raw()));
        let _garbage = realm.new_string("garbage");
        assert_eq!(realm.object_count(), 4);

        // Tiny step budget → many incremental slices; same result as a full GC.
        let stats = realm.collect_incremental(&[obj], 1);
        assert_eq!(stats.marked, 3); // obj, name, items (cycle held)
        assert_eq!(stats.swept, 1); // the unreachable string
        assert!(realm.is_live(obj) && realm.is_live(name) && realm.is_live(items));
        assert_eq!(realm.string_value(name).as_deref(), Some("widget"));
    }

    #[test]
    fn minor_collection_with_write_barrier_keeps_old_to_young_edge() {
        let mut realm = Realm::new();
        // Create an object and promote it to the old generation via a major GC.
        let parent = realm.new_object();
        realm.collect(&[parent]);

        // Now attach a freshly-allocated (young) string — the `set_property`
        // write barrier records the old→young edge.
        let child = realm.new_string("attached");
        realm.set_property(parent, "child", NanBox::handle(child.to_raw()));
        let _garbage = realm.new_string("garbage"); // young, unreferenced

        // A minor collection frees only the young garbage; `child`, reachable
        // solely through the old `parent`, survives thanks to the barrier.
        let stats = realm.collect_minor(&[parent]);
        assert_eq!(stats.swept, 1);
        assert!(realm.is_live(parent) && realm.is_live(child));
        assert_eq!(realm.string_value(child).as_deref(), Some("attached"));
    }

    // ---- C1: unbounded-array OOM guard --------------------------------------

    #[test]
    fn set_element_refuses_to_grow_past_cap_instead_of_aborting() {
        let mut realm = Realm::new();
        let arr = realm.new_array(alloc::vec![NanBox::number(1.0)]);
        let cap = realm.limits.max_array_len;
        // A huge index (`a[1e9] = 1`, well past the 100M cap) must be refused,
        // not turned into a multi-gigabyte `Vec::resize`.
        assert!(!realm.set_element(arr, 1_000_000_000, NanBox::number(2.0)));
        // The array is untouched and still tiny.
        assert_eq!(realm.array_length(arr), Some(1));
        // The boundary: exactly `cap` is past the last valid index (`cap - 1`).
        assert!(!realm.set_element(arr, cap, NanBox::number(3.0)));
        // `usize::MAX` would overflow `index + 1`; `checked_add` refuses it.
        assert!(!realm.set_element(arr, usize::MAX, NanBox::number(4.0)));
        assert_eq!(realm.array_length(arr), Some(1));
    }

    #[test]
    fn set_array_length_sparse_past_cap() {
        let mut realm = Realm::new();
        let arr = realm.new_array(Vec::new());
        // `a.length = 1e9` (> 100M cap) is a *sparse* length: the dense backing is
        // not grown (no multi-gigabyte allocation), but `length` reports the value.
        assert!(realm.set_array_length(arr, 1_000_000_000));
        assert_eq!(realm.array_length(arr), Some(1_000_000_000));
        // A modest length within the cap resizes for real and drops the override.
        assert!(realm.set_array_length(arr, 5));
        assert_eq!(realm.array_length(arr), Some(5));
        // Growing back past the cap re-arms the sparse override.
        assert!(realm.set_array_length(arr, 4_294_967_295));
        assert_eq!(realm.array_length(arr), Some(4_294_967_295));
    }

    #[test]
    fn set_element_within_cap_still_grows() {
        let mut realm = Realm::new();
        let arr = realm.new_array(Vec::new());
        assert!(realm.set_element(arr, 10, NanBox::number(7.0)));
        assert_eq!(realm.array_length(arr), Some(11));
        assert_eq!(realm.get_element(arr, 10), NanBox::number(7.0));
    }

    // ---- P4: byte-exact string equality / ordering --------------------------

    #[test]
    fn strict_equals_distinguishes_lone_surrogates() {
        let mut realm = Realm::new();
        // "\uD800" and "\uDC00" are distinct lone surrogates. The old lossy
        // `materialize()` mapped both to U+FFFD and wrongly compared them equal;
        // byte comparison keeps them distinct.
        let hi = realm.new_string_wtf8(crate::wtf8::from_utf16(&[0xD800]));
        let lo = realm.new_string_wtf8(crate::wtf8::from_utf16(&[0xDC00]));
        let hi2 = realm.new_string_wtf8(crate::wtf8::from_utf16(&[0xD800]));
        assert!(!realm.strict_equals(NanBox::handle(hi.to_raw()), NanBox::handle(lo.to_raw())));
        // Equal content in distinct allocations is still equal.
        assert!(realm.strict_equals(NanBox::handle(hi.to_raw()), NanBox::handle(hi2.to_raw())));
    }

    #[test]
    fn strict_equals_and_ordering_on_plain_strings_unchanged() {
        let mut realm = Realm::new();
        let a = realm.new_string("apple");
        let a2 = realm.new_string("apple");
        let b = realm.new_string("banana");
        let (na, na2, nb) = (
            NanBox::handle(a.to_raw()),
            NanBox::handle(a2.to_raw()),
            NanBox::handle(b.to_raw()),
        );
        assert!(realm.strict_equals(na, na2));
        assert!(!realm.strict_equals(na, nb));
        assert_eq!(realm.less_than(na, nb), NanBox::boolean(true));
        assert_eq!(realm.less_than(nb, na), NanBox::boolean(false));
        // A concatenated rope (no single leaf) compares correctly too.
        let joined = {
            let r = realm.heap.get(a).unwrap().as_str().unwrap().clone();
            let suffix = Rope::leaf("!");
            realm.heap.alloc(Cell::Str(r.concat(&suffix)))
        };
        let nj = NanBox::handle(joined.to_raw());
        assert!(!realm.strict_equals(na, nj)); // "apple" != "apple!"
        assert_eq!(realm.less_than(na, nj), NanBox::boolean(true));
    }

    // ---- H3: truthy without materializing -----------------------------------

    #[test]
    fn truthy_on_strings_is_emptiness_only() {
        let mut realm = Realm::new();
        let empty = realm.new_string("");
        let nonempty = realm.new_string("x");
        assert!(!realm.truthy(NanBox::handle(empty.to_raw())));
        assert!(realm.truthy(NanBox::handle(nonempty.to_raw())));
        // A lone surrogate is a one-code-unit, non-empty string → truthy.
        let surr = realm.new_string_wtf8(crate::wtf8::from_utf16(&[0xD800]));
        assert!(realm.truthy(NanBox::handle(surr.to_raw())));
    }

    // ---- P2: leaf-byte borrow accessor --------------------------------------

    #[test]
    fn string_leaf_bytes_borrows_when_unconcatenated() {
        let mut realm = Realm::new();
        let leaf = realm.new_string("hi");
        assert_eq!(realm.string_leaf_bytes(leaf), Some(&b"hi"[..]));
        // A concatenated rope (one too long to be joined into a single leaf
        // or copied into an append buffer) has no single backing slice.
        let tail = "!".repeat(5000);
        let joined = {
            let r = realm.heap.get(leaf).unwrap().as_str().unwrap().clone();
            realm.heap.alloc(Cell::Str(r.concat(&Rope::leaf(&tail))))
        };
        assert_eq!(realm.string_leaf_bytes(joined), None);
        assert_eq!(
            realm.string_bytes(joined).as_deref(),
            Some(alloc::format!("hi{tail}").as_bytes())
        );
        // A non-string cell yields `None`.
        let arr = realm.new_array(Vec::new());
        assert_eq!(realm.string_leaf_bytes(arr), None);
    }

    // ---- H/GC: weak-key (ephemeron) side-table pruning ----------------------

    /// Populates every value-reachable side-table with `n` short-lived entries,
    /// returning nothing (all keys go out of scope), so a full `collect` should
    /// reclaim them all.
    #[cfg(test)]
    fn populate_side_tables(realm: &mut Realm, n: usize) {
        for i in 0..n {
            // aux_props: a named property on an array cell.
            let arr = realm.new_array(alloc::vec![NanBox::number(i as f64)]);
            realm.set_property(arr, "tag", NanBox::number(i as f64));
            // fn_protos + fn_ctor: a function, with its `.prototype` materialized.
            let f = realm.new_vm_function(1_000_000 + i as u32, Vec::new());
            realm.fn_ctor.insert(1_000_000 + i as u32, f);
            let _proto = realm.function_prototype(1_000_000 + i as u32);
            // symbols_by_id: a fresh symbol (not referenced anywhere afterwards).
            let _sym = realm.new_symbol("s");
            // frozen/sealed/non_extensible_arrays: freeze a throwaway array.
            let fa = realm.new_array(alloc::vec![NanBox::number(0.0)]);
            realm.freeze_object(fa);
        }
    }

    #[test]
    fn weak_key_side_tables_do_not_leak_across_collections() {
        let mut realm = Realm::new();
        // Baseline: nothing in the side-tables.
        assert_eq!(realm.side_table_lens(), [0; 7]);

        // Repeatedly create short-lived state, drop it, and full-collect. The
        // side-table lengths must return to baseline each iteration rather than
        // grow without bound.
        for _ in 0..5 {
            populate_side_tables(&mut realm, 50);
            // The tables actually filled up (sanity: not a no-op test).
            assert!(realm.side_table_lens().iter().any(|&l| l >= 50));
            realm.collect(&[]); // no roots: every populated key is now dead
            assert_eq!(
                realm.side_table_lens(),
                [0; 7],
                "weak-key entries for dead objects must be pruned by a full collect",
            );
        }
    }

    #[test]
    fn live_keys_keep_their_side_table_entries() {
        let mut realm = Realm::new();

        // An array with an aux property, kept rooted.
        let arr = realm.new_array(alloc::vec![NanBox::number(7.0)]);
        realm.set_property(arr, "tag", NanBox::number(42.0));

        // A frozen array, kept rooted.
        let fa = realm.new_array(alloc::vec![NanBox::number(1.0)]);
        realm.freeze_object(fa);

        // A function with a materialized prototype + constructor back-ref, rooted.
        let fid = 7u32;
        let f = realm.new_vm_function(fid, Vec::new());
        realm.fn_ctor.insert(fid, f);
        let proto = realm.function_prototype(fid);

        // A symbol used as a property key on a rooted object (the symbol cell is
        // reachable only via the `\0sym:{id}` key string — the ephemeron expand
        // must keep it alive).
        let host = realm.new_object();
        let sym = realm.new_symbol("k");
        let (_d, sid) = realm.symbol_at(sym).unwrap();
        let symkey = alloc::format!("\u{0}sym:{sid}");
        realm.set_property(host, &symkey, NanBox::number(99.0));

        // Also create a pile of dead entries that SHOULD be pruned.
        populate_side_tables(&mut realm, 30);

        realm.collect(&[arr, fa, f, proto, host]);

        // The live-key entries survived with their aux state intact.
        assert!(realm.is_live(arr));
        assert_eq!(realm.get_property(arr, "tag"), Some(NanBox::number(42.0)));
        assert!(realm.is_live(fa) && realm.is_frozen(fa));
        assert!(realm.is_live(f) && realm.is_live(proto));
        // The function's prototype is still the same object, with `constructor`
        // pointing back at the (live) function.
        assert_eq!(realm.function_prototype(fid), proto);
        let ctor = realm
            .get_property(proto, "constructor")
            .and_then(|v| v.as_handle());
        assert_eq!(ctor, Some(f.to_raw()));
        // The symbol is still resolvable by id and the symbol-keyed property reads.
        assert!(realm.is_live(sym));
        assert_eq!(realm.symbol_for_id(sid), Some(sym));
        assert_eq!(
            realm.get_property(host, &symkey),
            Some(NanBox::number(99.0))
        );

        // The dead entries were pruned: only the live ones remain.
        let [aux, protos, ctors, syms, frozen, sealed, nonext] = realm.side_table_lens();
        assert_eq!(aux, 1, "only the rooted array's aux entry remains");
        assert_eq!(protos, 1);
        assert_eq!(ctors, 1);
        assert_eq!(syms, 1, "only the in-use symbol remains");
        assert_eq!(frozen, 1);
        assert_eq!(sealed, 1);
        assert_eq!(nonext, 1);
    }

    #[test]
    fn ephemeron_value_can_keep_another_entrys_key_alive() {
        // Entry A: aux_props[arr_a] = aux object whose property points at arr_b.
        // Entry B: aux_props[arr_b] = aux object with a tag.
        // While arr_a is rooted, A's value keeps arr_b reachable, so B must
        // survive (the ephemeron fixpoint), even though arr_b is not a direct root.
        let mut realm = Realm::new();
        let arr_a = realm.new_array(alloc::vec![NanBox::number(1.0)]);
        let arr_b = realm.new_array(alloc::vec![NanBox::number(2.0)]);
        // A.value -> arr_b (a handle property on A's aux object).
        realm.set_property(arr_a, "next", NanBox::handle(arr_b.to_raw()));
        // B has its own aux entry.
        realm.set_property(arr_b, "tag", NanBox::number(99.0));

        // Only arr_a is rooted; arr_b is reachable solely through A's aux value.
        realm.collect(&[arr_a]);

        assert!(realm.is_live(arr_a), "rooted key A survives");
        assert!(
            realm.is_live(arr_b),
            "A's aux value keeps B's key alive (ephemeron fixpoint)",
        );
        // Both aux entries survived, with B's tag still readable.
        assert_eq!(realm.get_property(arr_b, "tag"), Some(NanBox::number(99.0)));
        assert_eq!(
            realm
                .get_property(arr_a, "next")
                .and_then(|v| v.as_handle()),
            Some(arr_b.to_raw()),
        );
    }

    #[test]
    fn compaction_prunes_dead_weak_keys_and_keeps_live_ones() {
        let mut realm = Realm::new();
        // A rooted frozen array with an aux property, plus dead side-table state.
        let _g = realm.new_string("garbage");
        let arr = realm.new_array(alloc::vec![NanBox::number(1.0)]);
        realm.set_property(arr, "tag", NanBox::number(5.0));
        realm.freeze_object(arr);
        populate_side_tables(&mut realm, 20); // all dead

        let mut roots = [arr];
        realm.compact(&mut roots);
        let arr2 = roots[0];

        // The live array's weak-key state followed it to its new handle; the dead
        // entries were pruned (not relocated).
        assert!(realm.is_frozen(arr2));
        assert_eq!(realm.get_property(arr2, "tag"), Some(NanBox::number(5.0)));
        let [aux, _p, _c, _s, frozen, sealed, nonext] = realm.side_table_lens();
        assert_eq!(
            aux, 1,
            "only the live array's aux entry survived compaction"
        );
        assert_eq!((frozen, sealed, nonext), (1, 1, 1));
    }

    #[test]
    fn minor_collection_does_not_free_live_side_table_values() {
        // A minor collection must not prune the weak-key tables, but it must also
        // not free the values they point at (it roots them all).
        let mut realm = Realm::new();
        let arr = realm.new_array(alloc::vec![NanBox::number(1.0)]);
        realm.set_property(arr, "tag", NanBox::number(3.0));
        // The aux entry exists.
        assert!(realm.side_table_lens()[0] >= 1);
        // A minor collection keeps the aux object alive even though `arr` is the
        // only thing referencing it and we pass it as a root.
        realm.collect_minor(&[arr]);
        assert!(realm.is_live(arr));
        assert_eq!(realm.get_property(arr, "tag"), Some(NanBox::number(3.0)));
    }

    /// A minor collection visits only the side-table entries made since the
    /// last collection (`gc_side_log`): it prunes the dead young keys' entries,
    /// keeps a young value an old key entered, and leaves older entries alone.
    #[test]
    fn minor_collection_walks_only_the_new_side_table_entries() {
        let mut realm = Realm::new();
        let old = realm.new_array(alloc::vec![NanBox::number(1.0)]);
        realm.set_property(old, "first", NanBox::number(1.0));
        realm.freeze_object(old);
        realm.collect_minor(&[old]);
        assert!(
            realm.gc_side_log.is_empty()
                && realm.gc_symbol_log.is_empty()
                && realm.aux_props.fresh_keys().is_empty()
        );
        // An old key gains a young value: a new aux property object, holding
        // the only reference to another young object.
        let old2 = realm.new_array(alloc::vec![NanBox::number(2.0)]);
        realm.collect_minor(&[old, old2]);
        let fresh = realm.new_object();
        realm.set_property(fresh, "v", NanBox::number(7.0));
        let fresh_val = NanBox::handle(fresh.to_raw());
        realm.set_property(old2, "late", fresh_val);
        // Young keys that die.
        populate_side_tables(&mut realm, 20);
        assert!(
            !realm.gc_side_log.is_empty()
                && !realm.gc_symbol_log.is_empty()
                && !realm.aux_props.fresh_keys().is_empty()
        );
        realm.collect_minor(&[old, old2]);
        assert!(
            realm.gc_side_log.is_empty()
                && realm.gc_symbol_log.is_empty()
                && realm.aux_props.fresh_keys().is_empty()
        );
        let [aux, _protos, _ctors, syms, frozen, sealed, nonext] = realm.side_table_lens();
        assert_eq!(aux, 2, "the two live arrays' aux entries");
        assert_eq!(syms, 0, "the dead symbols' entries");
        assert_eq!((frozen, sealed, nonext), (1, 1, 1), "only `old` is frozen");
        assert!(realm.is_frozen(old));
        assert_eq!(realm.get_property(old, "first"), Some(NanBox::number(1.0)));
        // The young value an old key entered survived with it.
        assert_eq!(realm.get_property(old2, "late"), Some(fresh_val));
        assert_eq!(realm.get_property(fresh, "v"), Some(NanBox::number(7.0)));
        // A full collection agrees.
        realm.collect(&[old, old2]);
        assert_eq!(realm.side_table_lens()[0], 2);
        assert_eq!(realm.get_property(fresh, "v"), Some(NanBox::number(7.0)));
    }

    /// A compaction keeps ages, so a young survivor's side-table entries are in
    /// no log afterwards: the next minor collection walks the tables whole.
    #[test]
    fn minor_collection_after_compaction_keeps_young_side_table_values() {
        let mut realm = Realm::new();
        let arr = realm.new_array(alloc::vec![NanBox::number(1.0)]);
        realm.set_property(arr, "tag", NanBox::number(3.0));
        let dead = realm.new_array(alloc::vec![NanBox::number(2.0)]);
        realm.set_property(dead, "tag", NanBox::number(4.0));
        let mut roots = [arr];
        realm.compact(&mut roots);
        let arr = roots[0];
        assert!(realm.gc_side_walk_all);
        assert_eq!(realm.heap.age(arr), Some(0), "compaction keeps ages");
        realm.collect_minor(&[arr]);
        assert!(!realm.gc_side_walk_all);
        assert_eq!(realm.get_property(arr, "tag"), Some(NanBox::number(3.0)));
        assert_eq!(realm.side_table_lens()[0], 1);
        // And the logged walk resumes.
        realm.collect_minor(&[arr]);
        assert_eq!(realm.get_property(arr, "tag"), Some(NanBox::number(3.0)));
    }
}
