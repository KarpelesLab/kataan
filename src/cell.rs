//! Heap cells — the reference types the managed heap holds (`ROADMAP.md` §3).
//!
//! A NaN-boxed handle can point at any *reference* value, not just a plain
//! object: a string, an array, a function, … all live on the heap. `Cell` is
//! that sum — what a [`heap::Heap`](crate::heap::Heap) slot actually stores in
//! the performance model. This turn covers the three core kinds:
//! - `Cell::Object` — a shape + slots object,
//! - `Cell::Str` — a string *value*, backed by a [`rope::Rope`](crate::rope::Rope)
//!   so concatenation stays O(1),
//! - `Cell::Array` — a dense vector of element values.
//!
//! A cell knows how to enumerate its outgoing handles, so the collector traces a
//! mixed object/array/string graph uniformly: objects report their property
//! slots, arrays their elements, strings nothing.
//!
//! Pure, safe `alloc`-only Rust.

use crate::env::Scope;
use crate::gc::Trace;
use crate::heap::Handle;
use crate::nanbox::NanBox;
use crate::object::Object;
use crate::rope::Rope;
use alloc::vec::Vec;

mod shared;
pub use shared::SharedBlock;

/// A `Promise`'s settlement status.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PromiseStatus {
    /// Not yet settled.
    Pending,
    /// Settled with a value.
    Fulfilled,
    /// Settled with a reason.
    Rejected,
}

/// A `then` reaction: the handlers to run on settlement and the dependent
/// promise to settle with their result.
pub struct Reaction {
    /// Called on fulfillment (`undefined` to pass through).
    pub on_fulfilled: NanBox,
    /// Called on rejection (`undefined` to pass through).
    pub on_rejected: NanBox,
    /// The promise produced by `then`, settled with the handler's result.
    pub result: Handle,
    /// A `finally` reaction: the callback runs for side effects but the result
    /// mirrors the original promise (its value/rejection passes through).
    pub finally: bool,
    /// An `await`'s resumption (`KATAAN_AWAIT_DIRECT`): both handlers and
    /// `result` are the suspended VM frame's holder (an async function's
    /// frame cell, or an async generator), which the job resumes directly —
    /// no resume functions are made, and nothing is settled.
    pub resume: bool,
    /// A foreign capability's `(resolve, reject)`: when set, the reaction
    /// job hands the outcome to these (NewPromiseReactionJob's
    /// `promiseCapability`) instead of settling `result`.
    pub cap: Option<(NanBox, NanBox)>,
    /// The host's async context when the reaction was registered (see
    /// [`Interp::async_context`](crate::nbexec::Interp::async_context)),
    /// restored while its job runs: `undefined` when none was set.
    pub ctx: NanBox,
}

/// A `Promise`'s internal state, held inline in its heap cell (the resolving
/// functions and reactions name the promise by handle).
pub struct PromiseState {
    /// The settlement status.
    pub status: PromiseStatus,
    /// The fulfillment value or rejection reason.
    pub value: NanBox,
    /// Reactions registered while pending, drained on settlement.
    pub reactions: Vec<Reaction>,
    /// The spec's `[[AlreadyResolved]]` flag (25.6.1.3 CreateResolvingFunctions):
    /// set the first time one of this promise's *resolve/reject* functions is
    /// invoked. Because resolving with a thenable defers the actual settlement to
    /// a later job, the promise can still be `Pending` after a resolve has been
    /// committed — this flag records that commitment so a subsequent reject (e.g.
    /// from a `Promise` executor that throws *after* calling `resolve`) is ignored.
    pub already_resolved: bool,
    /// The promise has (or had) an auxiliary own-property object or an
    /// explicitly set `[[Prototype]]` (see `Realm::mark_array_side_state`):
    /// while `false`, it owns no property and its `[[Prototype]]` is the
    /// realm's default for promises, with no side-table lookup.
    pub tainted: bool,
    /// The spec's `[[PromiseIsHandled]]`: set once any reaction (a `then`, an
    /// `await`) has been registered on the promise. Drives the host's
    /// rejection tracking (`Interp::track_promise_rejections`).
    pub is_handled: bool,
    /// `0`, or the tag of the created realm (`Realm::realm_tag`) whose
    /// default `%Promise.prototype%` (`Realm::realm_defaults`) this promise
    /// reports while it is not `tainted`.
    pub realm_tag: u8,
}

/// A suspended bytecode-VM activation: a sync or async generator's frame
/// (reached through its generator object's hidden slot) or an async
/// function's (the cell is itself the frame's controller, the target of its
/// `await` resume reactions). One cell holds everything a resumption needs, so a
/// resume reads the state and moves the register file out with one heap
/// access, and a suspension moves it back with another.
///
/// Never a user-visible value. While the activation runs, `regs` is empty:
/// the register file is the running frame's (rooted as any running frame's
/// is), and comes back at the next suspension.
pub struct VmFrame {
    /// The function-table index of the activation's function.
    pub func: u32,
    /// The resumption point (the op a resumption continues at).
    pub pc: u32,
    /// Where a `next(v)` resumption's value lands.
    pub dst: u16,
    /// The generator state (`GEN_*` in `nbvm`); unused by an async
    /// function's frame.
    pub state: u8,
    /// The register file.
    pub regs: Vec<NanBox>,
    /// The active exception handlers, innermost last: `(catch pc, register)`.
    pub handlers: Vec<(usize, u16)>,
    /// An async function's result promise, or an async generator's request
    /// queue (an array of `[kind, value, promise]`); else `undefined`.
    pub aux: NanBox,
    /// An async function's resume reactions `(on fulfilled, on rejected)`,
    /// made once at its first `await` and reused by every later one.
    pub resume_fns: (NanBox, NanBox),
    /// The function value this is an activation of, recorded only while
    /// several realms exist (resuming re-enters that function's realm).
    pub callee: NanBox,
}

impl VmFrame {
    /// Every value the frame holds (for tracing and relocation).
    fn values_mut(&mut self) -> impl Iterator<Item = &mut NanBox> {
        self.regs.iter_mut().chain([
            &mut self.aux,
            &mut self.resume_fns.0,
            &mut self.resume_fns.1,
            &mut self.callee,
        ])
    }

    fn values(&self) -> impl Iterator<Item = &NanBox> {
        self.regs.iter().chain([
            &self.aux,
            &self.resume_fns.0,
            &self.resume_fns.1,
            &self.callee,
        ])
    }
}

/// The free/release hook for an externally-owned byte region, run once when the
/// backing [`ByteStore::External`] is dropped (swept). `ptr`/`len` are exactly
/// the values passed to [`ByteStore::external`].
pub type ExternFree = unsafe fn(ptr: *mut u8, len: usize);

/// The contiguous byte backing of an `ArrayBuffer` / typed array.
///
/// `Owned` is a heap `Vec<u8>` the engine manages. `External` is a caller-owned
/// region wrapped zero-copy (e.g. an IPC shared-memory page): the engine reads
/// and writes it in place and never moves it (the moving GC relocates the
/// `Cell`'s 24-byte header, not the region the pointer addresses), and frees it
/// via the optional [`ExternFree`] hook when the cell is collected.
///
/// `repr(u8)`: a defined layout (a tag byte first, then the variant's
/// fields), so compiled code can tell an `Owned` store from the others and
/// read its `Vec` at probed offsets (`jit_typed_layout`).
#[repr(u8)]
pub enum ByteStore {
    /// Engine-owned bytes.
    Owned(Vec<u8>),
    /// A zero-copy wrapper over a caller-owned region.
    External(ExternalBytes),
    /// The data block of a `SharedArrayBuffer`: refcounted so the *same* bytes
    /// can back an `ArrayBuffer` object in more than one agent's heap (each agent
    /// has its own [`crate::heap::Heap`], but they share this block — exactly the
    /// spec's "the same Shared Data Block").
    Shared(alloc::sync::Arc<SharedBlock>),
    /// A fixed-length view of the first `len` bytes of a growable Shared Data
    /// Block: the `SharedArrayBuffer` a shared `WebAssembly.Memory` handed
    /// out before it grew keeps reporting its old length (the block, shared
    /// with every newer buffer, never shrinks below it).
    SharedFixed(alloc::sync::Arc<SharedBlock>, usize),
}

/// A zero-copy wrapper over an external byte region (see [`ByteStore::External`]).
/// Its [`Drop`] runs the optional free hook exactly once; a move (GC compaction)
/// is a bitwise copy and does not drop, so the region is freed only on sweep.
pub struct ExternalBytes {
    ptr: *mut u8,
    len: usize,
    free: Option<ExternFree>,
}

impl ByteStore {
    /// Wraps an external region. `ptr` must be non-null, valid for reads/writes
    /// of `len` bytes, and remain valid until `free` (if any) is called on drop;
    /// if `free` is `None` the region must outlive the realm.
    ///
    /// # Safety
    /// The caller upholds the validity/lifetime contract above.
    #[must_use]
    #[allow(unsafe_code)]
    pub unsafe fn external(ptr: *mut u8, len: usize, free: Option<ExternFree>) -> Self {
        ByteStore::External(ExternalBytes { ptr, len, free })
    }

    /// The number of bytes.
    #[must_use]
    pub fn len(&self) -> usize {
        match self {
            ByteStore::Owned(v) => v.len(),
            ByteStore::External(e) => e.len,
            ByteStore::Shared(b) => b.len(),
            ByteStore::SharedFixed(_, n) => *n,
        }
    }

    /// Whether the store is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The bytes as a slice when this thread alone may touch them (an
    /// `Owned` or `External` store); `None` for a shared block, which other
    /// threads may be writing (use [`ByteStore::view`]).
    #[must_use]
    pub fn plain(&self) -> Option<&[u8]> {
        match self {
            ByteStore::Owned(v) => Some(v),
            // SAFETY: per the `external` contract, `ptr` is valid for `len` bytes
            // for the lifetime of this store (an audited primitive under the
            // crate's `unsafe_code = "deny"` policy).
            #[allow(unsafe_code)]
            ByteStore::External(e) => Some(unsafe { core::slice::from_raw_parts(e.ptr, e.len) }),
            ByteStore::Shared(_) | ByteStore::SharedFixed(..) => None,
        }
    }

    /// [`ByteStore::plain`], mutable.
    pub fn plain_mut(&mut self) -> Option<&mut [u8]> {
        match self {
            ByteStore::Owned(v) => Some(v),
            // SAFETY: as `plain`, and `&mut self` guarantees exclusive access.
            #[allow(unsafe_code)]
            ByteStore::External(e) => {
                Some(unsafe { core::slice::from_raw_parts_mut(e.ptr, e.len) })
            }
            ByteStore::Shared(_) | ByteStore::SharedFixed(..) => None,
        }
    }

    /// The Shared Data Block behind a shared store, and the length this
    /// store shows of it (`None` for a plain store).
    #[must_use]
    pub fn shared(&self) -> Option<(&alloc::sync::Arc<SharedBlock>, usize)> {
        match self {
            ByteStore::Shared(b) => Some((b, b.len())),
            ByteStore::SharedFixed(b, n) => Some((b, *n)),
            _ => None,
        }
    }

    /// A read view of the bytes, shared or not.
    #[must_use]
    pub fn view(&self) -> BytesRef<'_> {
        match self.shared() {
            Some((b, n)) => BytesRef::Shared(b, n),
            None => BytesRef::Plain(self.plain().unwrap_or(&[])),
        }
    }

    /// A read-write view of the bytes, shared or not.
    pub fn view_mut(&mut self) -> BytesMut<'_> {
        match self {
            ByteStore::Shared(b) => {
                let n = b.len();
                BytesMut::Shared(b, n)
            }
            ByteStore::SharedFixed(b, n) => BytesMut::Shared(b, *n),
            _ => BytesMut::Plain(self.plain_mut().unwrap_or(&mut [])),
        }
    }
}

/// A read view of a byte store: a plain slice, or a [`SharedBlock`] other
/// threads may be writing concurrently (every access copies through the
/// block's race-safe accessors).
#[derive(Clone, Copy)]
pub enum BytesRef<'a> {
    /// Bytes only this thread touches.
    Plain(&'a [u8]),
    /// A Shared Data Block, and the length this view shows of it (its
    /// length when the view was taken, or a fixed-length buffer's length).
    Shared(&'a SharedBlock, usize),
}

/// Whether `off..off + n` lies within `len` bytes.
#[inline]
fn fits(off: usize, n: usize, len: usize) -> bool {
    off.checked_add(n).is_some_and(|e| e <= len)
}

impl<'a> BytesRef<'a> {
    /// The number of bytes.
    #[must_use]
    pub fn len(&self) -> usize {
        match self {
            BytesRef::Plain(s) => s.len(),
            BytesRef::Shared(_, n) => *n,
        }
    }

    /// Whether there are no bytes.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The slice, when not shared.
    #[must_use]
    pub fn plain(&self) -> Option<&'a [u8]> {
        match self {
            BytesRef::Plain(s) => Some(s),
            BytesRef::Shared(..) => None,
        }
    }

    /// Byte `i`, or `None` out of bounds.
    #[must_use]
    pub fn byte(&self, i: usize) -> Option<u8> {
        match self {
            BytesRef::Plain(s) => s.get(i).copied(),
            BytesRef::Shared(b, n) => b.byte(i).filter(|_| i < *n),
        }
    }

    /// Copies `off..off + dst.len()` into `dst`; `false` (nothing copied)
    /// out of bounds.
    pub fn read(&self, off: usize, dst: &mut [u8]) -> bool {
        match self {
            BytesRef::Plain(s) => match off.checked_add(dst.len()).and_then(|e| s.get(off..e)) {
                Some(src) => {
                    dst.copy_from_slice(src);
                    true
                }
                None => false,
            },
            BytesRef::Shared(b, n) => fits(off, dst.len(), *n) && b.read(off, dst),
        }
    }

    /// `off..off + n` as a new vector, or `None` out of bounds.
    #[must_use]
    pub fn to_vec(&self, off: usize, n: usize) -> Option<Vec<u8>> {
        match self {
            BytesRef::Plain(s) => off
                .checked_add(n)
                .and_then(|e| s.get(off..e))
                .map(<[u8]>::to_vec),
            BytesRef::Shared(b, len) => b.to_vec(off, n).filter(|_| fits(off, n, *len)),
        }
    }

    /// Every byte, as a new vector.
    #[must_use]
    pub fn to_vec_all(&self) -> Vec<u8> {
        self.to_vec(0, self.len()).unwrap_or_default()
    }
}

/// A read-write view of a byte store (see [`BytesRef`]).
pub enum BytesMut<'a> {
    /// Bytes only this thread touches.
    Plain(&'a mut [u8]),
    /// A Shared Data Block, and the length this view shows of it (see
    /// [`BytesRef::Shared`]).
    Shared(&'a SharedBlock, usize),
}

impl BytesMut<'_> {
    /// The read view.
    #[must_use]
    pub fn as_ref(&self) -> BytesRef<'_> {
        match self {
            BytesMut::Plain(s) => BytesRef::Plain(s),
            BytesMut::Shared(b, n) => BytesRef::Shared(b, *n),
        }
    }

    /// The number of bytes.
    #[must_use]
    pub fn len(&self) -> usize {
        self.as_ref().len()
    }

    /// Whether there are no bytes.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The slice, when not shared.
    pub fn plain_mut(&mut self) -> Option<&mut [u8]> {
        match self {
            BytesMut::Plain(s) => Some(s),
            BytesMut::Shared(..) => None,
        }
    }

    /// Writes `src` at `off`; `false` (nothing written) out of bounds.
    pub fn write(&mut self, off: usize, src: &[u8]) -> bool {
        match self {
            BytesMut::Plain(s) => {
                match off.checked_add(src.len()).and_then(|e| s.get_mut(off..e)) {
                    Some(dst) => {
                        dst.copy_from_slice(src);
                        true
                    }
                    None => false,
                }
            }
            BytesMut::Shared(b, n) => fits(off, src.len(), *n) && b.write(off, src),
        }
    }

    /// Sets `n` bytes from `off` to `v`; `false` out of bounds.
    pub fn fill(&mut self, off: usize, n: usize, v: u8) -> bool {
        match self {
            BytesMut::Plain(s) => match off.checked_add(n).and_then(|e| s.get_mut(off..e)) {
                Some(dst) => {
                    dst.fill(v);
                    true
                }
                None => false,
            },
            BytesMut::Shared(b, len) => fits(off, n, *len) && b.fill(off, n, v),
        }
    }

    /// `memmove` of `n` bytes from `src` to `dst`; `false` out of bounds.
    pub fn copy_within(&mut self, src: usize, dst: usize, n: usize) -> bool {
        match self {
            BytesMut::Plain(s) => {
                let fits = |o: usize| o.checked_add(n).is_some_and(|e| e <= s.len());
                if !fits(src) || !fits(dst) {
                    return false;
                }
                s.copy_within(src..src + n, dst);
                true
            }
            BytesMut::Shared(b, len) => {
                fits(src, n, *len) && fits(dst, n, *len) && b.copy_within(src, dst, n)
            }
        }
    }
}

impl Drop for ExternalBytes {
    fn drop(&mut self) {
        if let Some(free) = self.free {
            // SAFETY: `free` was supplied for exactly this `(ptr, len)` and Drop
            // runs once (moves are bitwise and do not drop).
            #[allow(unsafe_code)]
            unsafe {
                free(self.ptr, self.len);
            }
        }
    }
}

/// A `Map`/`Set` cell's record of recent compactions (see
/// [`Cell::Collection`]'s `remaps`): `(epoch before, map)` pairs.
pub type CollRemaps = Vec<(u32, Vec<u32>)>;

/// [`Cell::Collection`]'s `default_proto` for the main realm's default.
pub const COLL_PROTO_MAIN: u8 = 1;

/// A heap-allocated reference value.
///
/// No `repr`: the enum takes its tag from the niche of an object's first
/// byte (its storage mode, which has only two valid values), so a cell is
/// exactly as large as an [`Object`] — the largest variant — and every
/// variant's tag is that same first byte, which compiled code reads (the
/// probed discriminants are verified by the JIT layout tests). Every other
/// variant's payload must fit after the first word: a larger one is boxed.
pub enum Cell {
    /// An ordinary object (shape + value slots).
    Object(Object),
    /// A string value (rope-backed for O(1) concatenation).
    Str(Rope),
    /// A dense array of element values.
    Array(ArrayElems),
    /// A captured variable's binding cell: one value, without the element
    /// storage a one-element array cell needs. Compiler-internal: reached only
    /// through `Op::CellGet` / `Op::CellSet` (and, as element 0, the element
    /// ops); never a user-visible value.
    Box(NanBox),
    /// Contiguous raw bytes — the backing store of an `ArrayBuffer` (and thus of
    /// the typed-array / `DataView` views over it). One byte per byte (no NaN-box
    /// blow-up); may wrap external memory zero-copy. Holds no handles.
    Bytes(ByteStore),
    /// A typed-array *view* over an `ArrayBuffer`'s [`Cell::Bytes`]: it owns no
    /// elements, reading/writing the shared bytes directly so sibling views and
    /// `DataView`s alias the same storage.
    TypedArray {
        /// The backing `ArrayBuffer`'s bytes cell (element reads/writes go here).
        buffer: Handle,
        /// The `[[ViewedArrayBuffer]]` — the `ArrayBuffer` *object* this view was
        /// created over. `.buffer` returns this handle directly (SameValue stable),
        /// and sibling views (`subarray`) propagate it so they share one object.
        array_buffer: Handle,
        /// Byte offset of the view's first element within the buffer.
        byte_offset: usize,
        /// Element count.
        length: usize,
        /// Element kind index into `TYPED_ARRAY_KINDS` (0..=8).
        kind: u8,
        /// A length-tracking view over a growable Shared Data Block
        /// (`Realm::mark_length_tracking`): its length is the block's
        /// current one past `byte_offset`, in elements — another agent may
        /// grow the block at any time — and `length` only the one it last
        /// saw (a sound bound for an element access, as a block never
        /// shrinks). Compiled code reads the block's length for such a
        /// view's `.length` (`jit::typed`).
        shared_tracking: bool,
        /// The view's `[[ViewedArrayBuffer]]` is immutable
        /// (`transferToImmutable` / `sliceToImmutable`): no element store
        /// may write through it. Fixed at creation — a buffer only becomes
        /// immutable as a fresh buffer, before any view of it exists — so
        /// element-store fast paths (the realm's and compiled code's) test
        /// this one byte and leave such a view to the general path, which
        /// throws.
        immutable: bool,
    },
    /// A bytecode-VM closure: an index into the running VM program's function
    /// table plus the captured cells (one-element arrays) it closes over. Its
    /// properties (`prototype`, user-assigned ones, …) live in the auxiliary
    /// object; `name` and `length` are synthesized
    /// from the table entry.
    VmFunction {
        /// Index into the VM program's function table.
        func: u32,
        /// Whether the closure owes the properties `MakeConstructor` gives
        /// it — its own `prototype` (a fresh object whose `constructor` is
        /// the closure) and the constructible marker — not yet made: they are
        /// made when first observed (see `Realm::defer_vm_fn_prototype`).
        /// While set, the closure has no auxiliary object.
        owes_proto: bool,
        /// The created realm the closure belongs to (GetFunctionRealm), by
        /// `Realm::running_realm`'s numbering: `0` for the main realm's — or
        /// for one the per-slot realm table (`Realm::created_fns`) records
        /// instead. Set only for a realm with default-prototype records
        /// (`Realm::realm_defaults`), whose `keep` every marking reaches from
        /// the closure, so the realm (and its number) outlives it. Compiled
        /// code's inline closure allocation writes the running realm's
        /// (`Realm::jit_vmfn_realm`).
        realm: u8,
        /// The captured cells, in the order the function's compiled body
        /// expects (see [`Captures`]).
        captures: Captures,
    },
    /// A host lexical environment held by a bytecode-VM function that uses
    /// dynamic scoping (a direct `eval` or `with`, `ROADMAP.md` §2.0). Never a
    /// user-visible value: it lives only in the VM's hidden bindings.
    Env(Scope),
    /// A built-in (native) function, identified by an id the interpreter maps to
    /// a Rust implementation.
    Native(u16),
    /// A **host** (dynamically-registered) native function: an index into the
    /// interpreter's host-function registry (`Interp::register_fn`, `ROADMAP.md`
    /// §4.0). Like [`Cell::Native`] it is a plain id — the boxed Rust closure it
    /// names lives in the interpreter, not the heap, so the moving GC relocates a
    /// trivial cell and the closure is never traced. The id space is disjoint
    /// from the built-in `u16` sentinels (this is a `u32` registry index).
    HostFn(u32),
    /// A native function bound to a heap value (e.g. a promise's resolve/reject,
    /// which carry the promise they settle).
    BoundNative {
        /// The built-in id.
        id: u16,
        /// The bound receiver (e.g. the promise to settle).
        target: Handle,
        /// For a built-in method of a family that shares one `id` and is
        /// told apart by its name string `target` (`RegExp.prototype.exec`,
        /// `String.prototype.slice`, …): the method's entry code in that
        /// family (`nbexec::native_entry`), which selects its implementation
        /// with no string matching. `0` for none. Derived from `id` and
        /// `target` when the cell is made or its target set, never stored
        /// apart from them.
        entry: u16,
    },
    /// A `Promise` (its settlement state, mutated through the heap's
    /// write-barriered `get_mut`).
    Promise(PromiseState),
    /// A `Date`: milliseconds since the Unix epoch (UTC).
    Date(f64),
    /// The internal-slot **data carrier** for a `Temporal.*` instance (one
    /// uniform record for every Temporal type, shared behind an `Rc`). This cell
    /// is **never** a user-visible value: it lives only inside a hidden
    /// (`"\0temporal"`) slot on an ordinary [`Cell::Object`] instance, so that
    /// all property machinery (get/set/defineProperty/isExtensible/…) applies to
    /// the instance for free. It holds no `Handle`s, so `Trace`/`Relocate` ignore
    /// it and `type_of` is irrelevant (it is never surfaced).
    TemporalData(alloc::rc::Rc<crate::temporal_iso::TemporalData>),
    /// A `RegExp`: its source pattern and flags (compiled on demand by the
    /// `regex` engine, so the variant itself carries no feature-gated type).
    RegExp {
        /// The pattern source, as **WTF-8 bytes**. A regex literal's `source`
        /// must reproduce the program text's code units exactly, and program
        /// text (from `eval` of a JS string) may hold lone surrogates, which
        /// `str` cannot represent.
        ///
        /// Shared (`Rc`): every evaluation of one regex literal makes a new
        /// RegExp with the literal's source and flags, which are then one
        /// allocation for all of them (see `Realm::new_regexp`).
        source: alloc::rc::Rc<[u8]>,
        /// The flags (e.g. `"gi"`).
        flags: alloc::rc::Rc<str>,
        /// The mutable `lastIndex` (where the next `g`/`y` search resumes).
        last_index: usize,
        /// A transient cache of the compiled program (RE-P1), populated on first
        /// match so a reused RegExp (`for(…) re.test(x)`, `str.replace(/…/g,…)`)
        /// is parsed+compiled once, not per call. It holds no heap handles (the
        /// compiled program is plain instructions), so `Trace`/`Relocate` ignore
        /// it; it is **not** serialized — a snapshot reconstructs the RegExp from
        /// `source`/`flags` with an empty cache, refilled lazily on first use.
        /// `lastIndex` is separate mutable state and is unaffected by the cache.
        #[cfg(feature = "regex")]
        compiled: core::cell::RefCell<Option<alloc::rc::Rc<crate::regex::Regex>>>,
    },
    /// A `Map` (`is_set = false`) or `Set` (`is_set = true`): insertion-ordered
    /// key/value entries (for a `Set`, the value equals the key).
    Collection {
        /// Whether this is a `Set` (vs a `Map`).
        is_set: bool,
        /// Whether this is a `WeakMap`/`WeakSet` (keys must be objects/symbols).
        is_weak: bool,
        /// Whether its `[[Prototype]]` is a realm's default for its kind
        /// (`Realm::link_collection_proto`): the `Map`/`Set` constructor's
        /// own `prototype`, recorded once instead of a side-table entry per
        /// collection — `0` for none, [`COLL_PROTO_MAIN`] for the main
        /// realm's, a created realm's tag (`Realm::realm_tag`) for that
        /// realm's. An explicit link made later (`setPrototypeOf`) takes
        /// precedence over it. A collection so flagged has no auxiliary
        /// object (no own named property) and is not host-exotic: gaining
        /// either turns the flag into an explicit link
        /// (`Realm::coll_default_to_explicit`). Compiled code compares it
        /// with the running realm's tag for collections
        /// (`Realm::jit_coll_tag`).
        default_proto: u8,
        /// The entries, in insertion order, compared by `SameValueZero`-ish
        /// strict equality. A deleted entry stays in place as a tombstone
        /// (`(hole, hole)`), so a live iterator's index cursor stays valid; the
        /// list is compacted only when tombstones dominate (see `epoch`).
        entries: Vec<(NanBox, NanBox)>,
        /// The number of live (non-tombstone) entries — the collection's `size`.
        live: u32,
        /// Live iterators attached and not yet exhausted. Compaction (which
        /// renumbers entries) waits for zero unless tombstones pile up.
        iters: u32,
        /// Bumped by every compaction; an iterator remembers the epoch its
        /// cursor belongs to.
        epoch: u32,
        /// The renumberings of the most recent compactions made while iterators
        /// were attached, as `(epoch before, map)` with `map[old] = new index of
        /// the first live entry at or after old`, so a cursor a few epochs
        /// behind is carried forward exactly (bounded; older cursors fall back
        /// to re-finding the last-yielded key). Boxed (and `None` while empty,
        /// as it almost always is) to keep the cell small.
        #[allow(clippy::box_collection)]
        remaps: Option<alloc::boxed::Box<CollRemaps>>,
        /// Lazily-built lookup index: a `SameValueZero`-compatible key hash to
        /// the indices in `entries` that hash to it (collisions are resolved by
        /// re-checking with the real equality, so the hash only has to be
        /// *consistent*, never injective). `None` means "not built or
        /// invalidated" — the next lookup rebuilds it.
        ///
        /// Without this, every `set`/`get`/`has`/`delete` linear-scanned
        /// `entries`, so filling a `Map` was quadratic in its size. It is
        /// deliberately *not* serialized and is dropped on GC relocation (which
        /// rewrites the handles that object keys hash by). Boxed to keep the
        /// cell small.
        index: Option<alloc::boxed::Box<crate::realm::CollIndex>>,
    },
    /// A `Symbol` primitive: an immutable description and a process-unique id.
    /// Symbols compare by identity (two `Symbol("x")` are distinct).
    Symbol {
        /// The optional description (`Symbol("desc").description`).
        description: alloc::boxed::Box<str>,
        /// A unique id, assigned at creation, giving the symbol its identity.
        id: u64,
    },
    /// A `BigInt` primitive — true arbitrary precision (a pure-Rust bignum).
    BigInt(crate::bignum::BigInt),
    /// A suspended VM activation ([`VmFrame`]): engine-internal, never a
    /// user-visible value.
    Frame(alloc::boxed::Box<VmFrame>),
    /// A `Proxy`: wraps a `target` object, routing property operations through a
    /// `handler` object's traps (`get`/`set`/`has`/`deleteProperty`).
    Proxy {
        /// The proxied object.
        target: Handle,
        /// The trap handler.
        handler: Handle,
        /// Whether the proxy has been revoked (`Proxy.revocable`); a revoked
        /// proxy throws on every operation.
        revoked: bool,
    },
}

// The tag lives in the object's niche (see [`Cell`]): a cell is an object's size.
const _: () = assert!(core::mem::size_of::<Cell>() == core::mem::size_of::<Object>());
// An array's payload (its inline elements included) fits after the tag word.
const _: () = assert!(core::mem::size_of::<ArrayElems>() + 8 <= core::mem::size_of::<Object>());

/// How many elements a [`Cell::Array`] keeps inline, in the cell itself
/// (see [`ArrayElems`]).
pub const ARRAY_INLINE_CAP: usize = 3;

/// [`ArrayElems`]' `[[Prototype]]` record for the first realm's
/// `%Array.prototype%`.
pub const ARRAY_PROTO_MAIN: u8 = 0;

/// [`ArrayElems`]' `[[Prototype]]` record for one set explicitly.
pub const ARRAY_PROTO_SET: u8 = 1;

/// [`ArrayElems`]'s `inline_len` while the elements live in the `Vec`.
pub const ARRAY_ON_HEAP: u8 = u8::MAX;

/// [`ArrayElems`]' side-state bit: the array has (or once had) state in one
/// of the realm's per-array side tables (see [`ArrayElems`]). Compiled code
/// tests the whole byte for zero, so every other side bit comes with this
/// one.
pub const ARRAY_SIDE_ANY: u8 = 1;

/// [`ArrayElems`]' side-state bit for an array whose indices may be the
/// host's: its auxiliary object holds (or once held) one of the internal
/// markers that make a cell's indices exotic — a boxed String primitive's
/// `\0prim` or a mapped `arguments` object's `\0argsmapped` (see
/// `Realm::note_aux_key`). While it is clear, a present dense element is
/// the array's own plain data property whatever named properties its
/// auxiliary object holds (an index accessor sits over a hole), so a read
/// of one needs no look at that object. Sticky.
pub const ARRAY_SIDE_HOST_INDICES: u8 = 2;

/// A [`Cell::Array`]'s elements (it dereferences to them as a slice), plus a
/// flag recording whether the array has ever had state in one of the realm's
/// per-array side tables — named properties or per-index attributes (an
/// auxiliary object), a sparse logical length, or a frozen/sealed mark. While
/// the flag is clear, the array's `length` is its element count and every
/// in-bounds element is a plain writable data property, which is what
/// compiled code's inline element paths test (one byte, instead of probing the
/// side tables). Sticky: a stale `true` only sends an access to the helper.
/// A second sticky flag records whether the array's `[[Prototype]]` was ever
/// set (a realm side-table entry, or an explicit `null`): while both are
/// clear, the array owns no named property and its prototype is the realm's
/// first `%Array.prototype%`, which is what an array iteration's open tests.
///
/// **Storage.** Up to [`ARRAY_INLINE_CAP`] elements are kept inline, in the
/// cell (`inline[..inline_len]`, the `Vec` empty), so a small array costs no
/// separate allocation; a larger one keeps them in the `Vec` (`inline_len ==`
/// [`ARRAY_ON_HEAP`]). Reading and writing elements in place works on either
/// (through the slice); changing the element count goes through
/// [`vec_mut`](ArrayElems::vec_mut), which first moves inline elements to
/// the `Vec` for good. Compiled code tests `inline_len` to find the elements
/// (all offsets probed, see `jit_cell_layout`).
///
/// **Queue mode.** A `shift` of a long array does not move its elements:
/// the array switches to queue mode, where the elements are
/// `elems[head..]` and the slots before `head` are dead (`undefined`), so
/// a run of `shift`s costs O(1) each, amortized (see
/// [`shift_front`](ArrayElems::shift_front)). Queue mode is
/// `inline_len == 0` with a `Vec` that owns a buffer, which no other state
/// has (an empty inline array's `Vec` is unallocated). Compiled code that
/// reads such an array by the inline rule sees it empty; the mode also
/// sets the side-state flag, which sends compiled code's element paths to
/// the helpers. [`vec_mut`](ArrayElems::vec_mut) leaves queue mode (moving
/// the elements down once).
#[repr(C)] // compiled code reads every field at probed offsets
#[derive(Clone)]
pub struct ArrayElems {
    elems: Vec<NanBox>,
    /// The side-state bits: [`ARRAY_SIDE_ANY`] (the sticky flag compiled
    /// code tests for zero) and [`ARRAY_SIDE_HOST_INDICES`], each set only
    /// with the first.
    side: u8,
    /// The array's `[[Prototype]]` record: [`ARRAY_PROTO_MAIN`] (the first
    /// realm's `%Array.prototype%`), [`ARRAY_PROTO_SET`] (set explicitly, a
    /// realm side-table entry or an explicit `null`; sticky), or a created
    /// realm's tag (`Realm::realm_tag`: that realm's `%Array.prototype%`, its
    /// default record). Compiled code compares it with the running realm's
    /// tag for arrays (`Realm::jit_array_tag`).
    proto_set: u8,
    inline_len: u8,
    /// Queue mode's dead prefix length (meaningless otherwise; compiled
    /// code's inline allocation leaves it unset).
    head: u32,
    /// The inline elements; past `inline_len` (and entirely, on the heap)
    /// always `undefined`, so no stale handle lingers there.
    inline: [NanBox; ARRAY_INLINE_CAP],
}

/// Captured values a closure keeps in its own cell (see [`Captures`]).
pub const CAPTURES_INLINE_CAP: usize = 2;

/// A [`Cell::VmFunction`]'s captured values (it dereferences to them as a
/// slice): up to [`CAPTURES_INLINE_CAP`] of them inline, in the cell
/// (`inline[..inline_len]`, the `Vec` empty), so a small closure costs no
/// allocation but its cell; more in the `Vec` (`inline_len ==`
/// [`ARRAY_ON_HEAP`]). A closure's captures are never resized once made:
/// compiled call sites memoize where they are (`jit::CallMemo`), under the
/// prototype epoch that every move of a cell bumps. Compiled code tests
/// `inline_len` to find them (offsets probed, see `jit_captures_offsets`).
#[repr(C)] // compiled code reads every field at probed offsets
#[derive(Clone)]
pub struct Captures {
    elems: Vec<NanBox>,
    inline_len: u8,
    /// Past `inline_len` (and entirely, on the heap) always `undefined`.
    inline: [NanBox; CAPTURES_INLINE_CAP],
}

impl Captures {
    /// The captures `vals`: inline when they fit.
    #[must_use]
    #[inline]
    pub fn from_slice(vals: &[NanBox]) -> Self {
        if vals.len() <= CAPTURES_INLINE_CAP {
            let mut inline = [NanBox::undefined(); CAPTURES_INLINE_CAP];
            inline[..vals.len()].copy_from_slice(vals);
            Self {
                elems: Vec::new(),
                inline_len: vals.len() as u8,
                inline,
            }
        } else {
            Self {
                elems: vals.to_vec(),
                inline_len: ARRAY_ON_HEAP,
                inline: [NanBox::undefined(); CAPTURES_INLINE_CAP],
            }
        }
    }

    /// The captured values.
    #[must_use]
    #[inline]
    pub fn as_slice(&self) -> &[NanBox] {
        if self.inline_len == ARRAY_ON_HEAP {
            &self.elems
        } else {
            &self.inline[..usize::from(self.inline_len)]
        }
    }

    /// The captured values, mutably (in place).
    #[inline]
    pub fn as_mut_slice(&mut self) -> &mut [NanBox] {
        if self.inline_len == ARRAY_ON_HEAP {
            &mut self.elems
        } else {
            &mut self.inline[..usize::from(self.inline_len)]
        }
    }
}

impl From<Vec<NanBox>> for Captures {
    /// Values that fit inline move there (and the `Vec` is freed).
    fn from(vals: Vec<NanBox>) -> Self {
        if vals.len() <= CAPTURES_INLINE_CAP {
            Self::from_slice(&vals)
        } else {
            Self {
                elems: vals,
                inline_len: ARRAY_ON_HEAP,
                inline: [NanBox::undefined(); CAPTURES_INLINE_CAP],
            }
        }
    }
}

impl PartialEq for Captures {
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl core::fmt::Debug for Captures {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_list().entries(self.as_slice()).finish()
    }
}

impl core::ops::Deref for Captures {
    type Target = [NanBox];
    #[inline]
    fn deref(&self) -> &[NanBox] {
        self.as_slice()
    }
}

impl core::ops::DerefMut for Captures {
    #[inline]
    fn deref_mut(&mut self) -> &mut [NanBox] {
        self.as_mut_slice()
    }
}

impl<'a> IntoIterator for &'a Captures {
    type Item = &'a NanBox;
    type IntoIter = core::slice::Iter<'a, NanBox>;
    fn into_iter(self) -> Self::IntoIter {
        self.as_slice().iter()
    }
}

/// The filler of unused inline element slots.
const INLINE_FILL: [NanBox; ARRAY_INLINE_CAP] = [NanBox::undefined(); ARRAY_INLINE_CAP];

impl ArrayElems {
    /// An array of `elems`: inline when they fit.
    #[must_use]
    #[inline]
    pub fn from_slice(elems: &[NanBox]) -> Self {
        if elems.len() <= ARRAY_INLINE_CAP {
            let mut inline = INLINE_FILL;
            inline[..elems.len()].copy_from_slice(elems);
            Self {
                elems: Vec::new(),
                side: 0,
                proto_set: ARRAY_PROTO_MAIN,
                inline_len: elems.len() as u8,
                head: 0,
                inline,
            }
        } else {
            Self::on_heap(elems.to_vec())
        }
    }

    /// An array whose elements stay in `elems` (whatever their count).
    fn on_heap(elems: Vec<NanBox>) -> Self {
        Self {
            elems,
            side: 0,
            proto_set: ARRAY_PROTO_MAIN,
            inline_len: ARRAY_ON_HEAP,
            head: 0,
            inline: INLINE_FILL,
        }
    }

    /// Whether the array has (or once had) side-table state.
    #[must_use]
    #[inline]
    pub fn has_side_state(&self) -> bool {
        self.side != 0
    }

    /// Records that the array has side-table state.
    #[inline]
    pub fn mark_side_state(&mut self) {
        self.side |= ARRAY_SIDE_ANY;
    }

    /// Whether the array's indices may be the host's
    /// ([`ARRAY_SIDE_HOST_INDICES`]).
    #[must_use]
    #[inline]
    pub fn has_host_indices(&self) -> bool {
        self.side & ARRAY_SIDE_HOST_INDICES != 0
    }

    /// Records that the array's indices may be the host's
    /// ([`ARRAY_SIDE_HOST_INDICES`]); side-table state too.
    pub fn mark_host_indices(&mut self) {
        self.side |= ARRAY_SIDE_ANY | ARRAY_SIDE_HOST_INDICES;
    }

    /// The side-state bits, for [`restore_side_bits`](Self::restore_side_bits)
    /// after the elements are replaced.
    #[must_use]
    #[inline]
    pub fn side_bits(&self) -> u8 {
        self.side
    }

    /// Gives the array back side-state bits it had
    /// ([`side_bits`](Self::side_bits)), keeping any it has now.
    #[inline]
    pub fn restore_side_bits(&mut self, bits: u8) {
        self.side |= bits;
    }

    /// Whether the array's `[[Prototype]]` may be other than the first
    /// realm's `%Array.prototype%`: set explicitly (ever), or a created
    /// realm's default.
    #[must_use]
    pub fn has_proto_set(&self) -> bool {
        self.proto_set != ARRAY_PROTO_MAIN
    }

    /// The array's `[[Prototype]]` record (see the field).
    #[must_use]
    #[inline]
    pub fn proto_tag(&self) -> u8 {
        self.proto_set
    }

    /// Records that the array's `[[Prototype]]` was set explicitly.
    pub fn mark_proto_set(&mut self) {
        self.proto_set = ARRAY_PROTO_SET;
    }

    /// Gives the array back the `[[Prototype]]` record `tag` it had (see
    /// [`proto_tag`](Self::proto_tag)), after its elements were replaced.
    pub fn restore_proto_tag(&mut self, tag: u8) {
        self.proto_set = tag;
    }

    /// Records that the array's `[[Prototype]]` is the default of the
    /// created realm tagged `tag` (`Realm::realm_tag`).
    pub fn set_realm_tag(&mut self, tag: u8) {
        debug_assert!(tag > ARRAY_PROTO_SET);
        self.proto_set = tag;
    }

    /// Whether the elements are inline (in the cell).
    #[must_use]
    #[inline]
    pub fn is_inline(&self) -> bool {
        self.inline_len != ARRAY_ON_HEAP && !self.is_queue()
    }

    /// Whether the array is in queue mode (see [`ArrayElems`]).
    #[must_use]
    #[inline]
    fn is_queue(&self) -> bool {
        self.inline_len == 0 && self.elems.capacity() != 0
    }

    /// The elements.
    #[must_use]
    #[inline]
    pub fn as_slice(&self) -> &[NanBox] {
        if self.inline_len == ARRAY_ON_HEAP {
            &self.elems
        } else if self.inline_len != 0 || self.elems.capacity() == 0 {
            &self.inline[..usize::from(self.inline_len)]
        } else {
            self.queue_slice()
        }
    }

    /// A queue's live elements (see [`ArrayElems`]).
    #[cold]
    #[inline(never)]
    fn queue_slice(&self) -> &[NanBox] {
        &self.elems[self.head as usize..]
    }

    /// The elements, mutably (in place: the count cannot change).
    #[inline]
    pub fn as_mut_slice(&mut self) -> &mut [NanBox] {
        if self.inline_len == ARRAY_ON_HEAP {
            &mut self.elems
        } else if self.inline_len != 0 || self.elems.capacity() == 0 {
            &mut self.inline[..usize::from(self.inline_len)]
        } else {
            self.queue_slice_mut()
        }
    }

    /// A queue's live elements, mutably.
    #[cold]
    #[inline(never)]
    fn queue_slice_mut(&mut self) -> &mut [NanBox] {
        &mut self.elems[self.head as usize..]
    }

    /// The element `Vec`, for an operation that may change the element
    /// count. Inline elements move to the `Vec` first, and stay there; a
    /// queue's move down to its start.
    #[inline]
    pub fn vec_mut(&mut self) -> &mut Vec<NanBox> {
        if self.inline_len != ARRAY_ON_HEAP {
            self.spill();
        }
        &mut self.elems
    }

    /// The shortest array whose `shift` enters queue mode rather than moving
    /// its elements (a short move is as cheap as the bookkeeping).
    const QUEUE_MIN: usize = 16;

    /// Removes and returns the first element (`None` when empty) — the
    /// element move of `Array.prototype.shift` on an array whose indices are
    /// all plain data properties. A long array enters queue mode (see
    /// [`ArrayElems`]) instead of moving every element down, so repeated
    /// shifts are O(1) amortized: the dead prefix is reclaimed once it is as
    /// long as the live part. Marks the side-state flag (compiled code's
    /// element paths must not read a queue).
    pub fn shift_front(&mut self) -> Option<NanBox> {
        if self.is_empty() {
            return None;
        }
        if !self.is_queue() {
            if self.inline_len != ARRAY_ON_HEAP
                || self.elems.len() < Self::QUEUE_MIN
                || u32::try_from(self.elems.len()).is_err()
            {
                return Some(self.vec_mut().remove(0));
            }
            self.inline_len = 0;
            self.head = 0;
            self.side |= ARRAY_SIDE_ANY;
        }
        let h = self.head as usize;
        let v = core::mem::replace(&mut self.elems[h], NanBox::undefined());
        self.head += 1;
        // Reclaimed once the dead prefix is twice the live part: not as soon
        // as it matches it, so the head room an `unshift` leaves (as long as
        // the live part, see `unshift_front`) survives an interleaved `shift`.
        let dead = self.head as usize;
        if dead >= 2 * (self.elems.len() - dead) + Self::QUEUE_MIN {
            self.elems.drain(..dead);
            self.head = 0;
        }
        Some(v)
    }

    /// Inserts `vs` before the first element — the element move of
    /// `Array.prototype.unshift` on an array whose indices are all plain
    /// data properties (a hole moves as a hole). A long array enters queue
    /// mode with head room before its elements, as long as the elements
    /// themselves, so a run of `unshift`s costs O(1) each, amortized,
    /// rather than moving every element per call. Marks the side-state flag
    /// as [`shift_front`](Self::shift_front) does.
    pub fn unshift_front(&mut self, vs: &[NanBox]) {
        let n = vs.len();
        if n == 0 {
            return;
        }
        if self.is_queue() && self.head as usize >= n {
            let at = self.head as usize - n;
            self.elems[at..at + n].copy_from_slice(vs);
            self.head = at as u32;
            return;
        }
        let live = self.len();
        let total = live + n;
        if total < Self::QUEUE_MIN {
            self.vec_mut().splice(0..0, vs.iter().copied());
            return;
        }
        // Rebuild as a queue: `room` dead slots (`undefined`), then `vs`, then
        // the elements.
        let room = total;
        if u32::try_from(room + total).is_err() {
            self.vec_mut().splice(0..0, vs.iter().copied());
            return;
        }
        let mut next = Vec::with_capacity(room + total);
        next.resize(room, NanBox::undefined());
        next.extend_from_slice(vs);
        next.extend_from_slice(self.as_slice());
        self.elems = next;
        self.inline = INLINE_FILL;
        self.inline_len = 0;
        self.head = room as u32;
        self.side |= ARRAY_SIDE_ANY;
    }

    /// Replaces the `delete` elements at `start` with `vs` (both clamped by
    /// the caller to the elements), returning the removed ones in order —
    /// the element moves of `Array.prototype.splice` on an array whose
    /// indices are all plain data properties (holes move as holes): one
    /// memmove of the tail.
    pub fn splice_at(&mut self, start: usize, delete: usize, vs: &[NanBox]) -> Vec<NanBox> {
        let v = self.vec_mut();
        let end = (start + delete).min(v.len());
        let start = start.min(end);
        v.splice(start..end, vs.iter().copied()).collect()
    }

    /// Appends `v`, keeping a queue in queue mode.
    pub fn push_back(&mut self, v: NanBox) {
        if self.is_queue() {
            self.elems.push(v);
        } else {
            self.vec_mut().push(v);
        }
    }

    /// Appends `vs`, keeping a queue in queue mode.
    pub fn extend_back(&mut self, vs: &[NanBox]) {
        if self.is_queue() {
            self.elems.extend_from_slice(vs);
        } else {
            self.vec_mut().extend_from_slice(vs);
        }
    }

    /// Removes and returns the last element, keeping a queue in queue mode.
    pub fn pop_back(&mut self) -> Option<NanBox> {
        if self.is_queue() {
            if self.is_empty() {
                return None;
            }
            self.elems.pop()
        } else {
            self.vec_mut().pop()
        }
    }

    /// Moves the inline elements to the `Vec` (with room to grow), or a
    /// queue's elements down to its start.
    #[cold]
    #[inline(never)]
    fn spill(&mut self) {
        if self.is_queue() {
            self.elems.drain(..self.head as usize);
            self.head = 0;
            self.inline_len = ARRAY_ON_HEAP;
            return;
        }
        let n = usize::from(self.inline_len);
        let mut v = Vec::with_capacity(2 * ARRAY_INLINE_CAP + 2);
        v.extend_from_slice(&self.inline[..n]);
        self.elems = v;
        self.inline = INLINE_FILL;
        self.inline_len = ARRAY_ON_HEAP;
    }

    /// The elements, by value.
    #[must_use]
    pub fn into_vec(mut self) -> Vec<NanBox> {
        if self.is_inline() {
            self.as_slice().to_vec()
        } else {
            core::mem::take(self.vec_mut())
        }
    }
}

impl Default for ArrayElems {
    fn default() -> Self {
        Self::from_slice(&[])
    }
}

impl PartialEq for ArrayElems {
    fn eq(&self, other: &Self) -> bool {
        self.side == other.side
            && self.proto_set == other.proto_set
            && self.as_slice() == other.as_slice()
    }
}

impl core::fmt::Debug for ArrayElems {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ArrayElems")
            .field("elems", &self.as_slice())
            .field("side", &self.side)
            .finish()
    }
}

impl From<Vec<NanBox>> for ArrayElems {
    /// Elements that fit inline move there (and the `Vec` is freed).
    fn from(elems: Vec<NanBox>) -> Self {
        if elems.len() <= ARRAY_INLINE_CAP {
            Self::from_slice(&elems)
        } else {
            Self::on_heap(elems)
        }
    }
}

impl core::ops::Deref for ArrayElems {
    type Target = [NanBox];
    #[inline]
    fn deref(&self) -> &[NanBox] {
        self.as_slice()
    }
}

impl core::ops::DerefMut for ArrayElems {
    #[inline]
    fn deref_mut(&mut self) -> &mut [NanBox] {
        self.as_mut_slice()
    }
}

impl<'a> IntoIterator for &'a ArrayElems {
    type Item = &'a NanBox;
    type IntoIter = core::slice::Iter<'a, NanBox>;
    fn into_iter(self) -> Self::IntoIter {
        self.as_slice().iter()
    }
}

impl<'a> IntoIterator for &'a mut ArrayElems {
    type Item = &'a mut NanBox;
    type IntoIter = core::slice::IterMut<'a, NanBox>;
    fn into_iter(self) -> Self::IntoIter {
        self.as_mut_slice().iter_mut()
    }
}

/// Runtime-probed byte layout of the `Cell::Object` variant for the generic-JIT
/// inline property-get fast path. Derived by pointer arithmetic on a real
/// `Cell::Object` instance (never hand-baked); verified by the JIT layout test.
#[cfg(all(feature = "jit", jit_native))]
#[derive(Clone, Copy, Debug)]
pub(crate) struct CellLayout {
    /// The `Cell::Object` discriminant byte value (tag at offset 0).
    pub object_disc: u8,
    /// Byte offset of the inner [`Object`] payload within the `Cell`.
    pub object_off: usize,
    /// The `Cell::Array` discriminant byte value (tag at offset 0) — for the
    /// inline array-element GET/SET fast paths.
    pub array_disc: u8,
    /// Byte offset of the inner `Vec<NanBox>` element store within a `Cell::Array`.
    pub array_vec_off: usize,
    /// Byte offset of the array's side-state flag ([`ArrayElems`]) within a
    /// `Cell::Array`.
    pub array_side_off: usize,
    /// Byte offset of the array's prototype-set flag ([`ArrayElems`]) within
    /// a `Cell::Array`.
    pub array_proto_set_off: usize,
    /// Byte offset of the array's inline element count ([`ARRAY_ON_HEAP`]
    /// while the elements are in the `Vec`) within a `Cell::Array`.
    pub array_inline_len_off: usize,
    /// Byte offset of the array's first inline element within a `Cell::Array`.
    pub array_inline_off: usize,
    /// The three words of an inline array's (empty) element `Vec`, as compiled
    /// code writes them when it makes a small array.
    pub array_empty_vec: [u64; 3],
}

/// The offsets of a [`Captures`]' `Vec`, `inline_len` byte and inline
/// values, relative to the `Captures`.
#[cfg(all(feature = "jit", jit_native))]
pub(crate) fn jit_captures_offsets() -> (usize, usize, usize) {
    use core::mem::offset_of;
    (
        offset_of!(Captures, elems),
        offset_of!(Captures, inline_len),
        offset_of!(Captures, inline),
    )
}

/// The byte layout of a `Cell::VmFunction`, for compiled code that identifies a
/// callee without a helper: `(discriminant, func_off, captures_off,
/// owes_proto_off, realm_off)`, the offsets relative to the `Cell` (the
/// captures being a [`Captures`]: see [`jit_captures_offsets`] for its
/// fields).
#[cfg(all(feature = "jit", jit_native))]
pub(crate) fn jit_vm_function_layout() -> (u8, usize, usize, usize, usize) {
    let cell = Cell::VmFunction {
        func: 7,
        owes_proto: false,
        realm: 0,
        captures: Captures::from_slice(&[NanBox::undefined()]),
    };
    let base = core::ptr::addr_of!(cell) as usize;
    // SAFETY: `cell` is a live, initialized `Cell`; its tag byte (the first, see
    // [`Cell`]) is in bounds and always a valid `u8`.
    #[allow(unsafe_code)]
    let disc = unsafe { *(base as *const u8) };
    let Cell::VmFunction {
        func,
        owes_proto,
        realm,
        captures,
    } = &cell
    else {
        unreachable!("just built a Cell::VmFunction")
    };
    (
        disc,
        core::ptr::addr_of!(*func) as usize - base,
        core::ptr::addr_of!(*captures) as usize - base,
        core::ptr::addr_of!(*owes_proto) as usize - base,
        core::ptr::addr_of!(*realm) as usize - base,
    )
}

/// The `Cell::Box` discriminant byte and the offset of its value within the
/// `Cell` (for the generic JIT's inline binding-cell reads and writes).
#[cfg(all(feature = "jit", jit_native))]
pub(crate) fn jit_box_layout() -> (u8, usize) {
    let cell = Cell::Box(NanBox::number(1.5));
    let base = core::ptr::addr_of!(cell) as usize;
    // SAFETY: `cell` is a live, initialized `Cell`; its tag byte (the first, see
    // [`Cell`]) is in bounds and always a valid `u8`.
    #[allow(unsafe_code)]
    let disc = unsafe { *(base as *const u8) };
    let Cell::Box(v) = &cell else {
        unreachable!("just built a Cell::Box")
    };
    (disc, core::ptr::addr_of!(*v) as usize - base)
}

/// The byte layout compiled code resumes a suspended generator frame through
/// (`crate::jit::gen_native`): the `Cell::Frame` discriminant byte, the
/// offset of its frame box's pointer word within the `Cell`, and the frame's
/// fields' offsets within the boxed [`VmFrame`] — its register file's buffer
/// pointer and length words and its handler stack's length word found on a
/// probe.
#[cfg(all(feature = "jit", jit_native))]
#[derive(Clone, Copy, Debug)]
pub(crate) struct FrameCellLayout {
    /// The `Cell::Frame` discriminant byte.
    pub disc: u8,
    /// `Cell`-relative offset of the `Box<VmFrame>` pointer word.
    pub boxed: usize,
    /// `VmFrame`-relative offsets of `func` (`u32`), `pc` (`u32`), `dst`
    /// (`u16`) and `state` (`u8`).
    pub func: usize,
    pub pc: usize,
    pub dst: usize,
    pub state: usize,
    /// `VmFrame`-relative offsets of the register file's buffer pointer and
    /// length words.
    pub regs_ptr: usize,
    pub regs_len: usize,
    /// `VmFrame`-relative offset of the handler stack's length word.
    pub handlers_len: usize,
}

/// The [`FrameCellLayout`], probed.
#[cfg(all(feature = "jit", jit_native))]
#[allow(unsafe_code)]
pub(crate) fn jit_frame_layout() -> FrameCellLayout {
    use core::mem::offset_of;
    let mut regs = Vec::with_capacity(7);
    regs.extend_from_slice(&[NanBox::undefined(); 3]);
    let mut handlers = Vec::with_capacity(9);
    handlers.extend_from_slice(&[(1usize, 1u16), (2, 2)]);
    let cell = Cell::Frame(alloc::boxed::Box::new(VmFrame {
        func: 0,
        pc: 0,
        dst: 0,
        state: 0,
        regs,
        handlers,
        aux: NanBox::undefined(),
        resume_fns: (NanBox::undefined(), NanBox::undefined()),
        callee: NanBox::undefined(),
    }));
    let base = core::ptr::addr_of!(cell) as usize;
    // SAFETY: `cell` is a live, initialized `Cell`; its tag byte (the first, see
    // [`Cell`]) is in bounds and always a valid `u8`.
    let disc = unsafe { *(base as *const u8) };
    let Cell::Frame(b) = &cell else {
        unreachable!("just built a Cell::Frame")
    };
    let boxed = core::ptr::addr_of!(*b) as usize - base;
    let f: &VmFrame = b;
    // A `Vec`'s three words, found by value on the probe (its pointer,
    // length and capacity all differ).
    let vec_word = |v: usize, want: usize| -> usize {
        assert_eq!(core::mem::size_of::<Vec<NanBox>>(), 3 * 8);
        (0..3)
            .find(|&k| {
                // SAFETY: a word of the live probe frame's `Vec` field.
                unsafe { *((v + k * 8) as *const usize) == want }
            })
            .expect("Vec word")
            * 8
    };
    let regs_at = core::ptr::addr_of!(f.regs) as usize;
    let handlers_at = core::ptr::addr_of!(f.handlers) as usize;
    let fbase = core::ptr::from_ref(f) as usize;
    FrameCellLayout {
        disc,
        boxed,
        func: offset_of!(VmFrame, func),
        pc: offset_of!(VmFrame, pc),
        dst: offset_of!(VmFrame, dst),
        state: offset_of!(VmFrame, state),
        regs_ptr: regs_at - fbase + vec_word(regs_at, f.regs.as_ptr() as usize),
        regs_len: regs_at - fbase + vec_word(regs_at, f.regs.len()),
        handlers_len: handlers_at - fbase + vec_word(handlers_at, f.handlers.len()),
    }
}

/// The `Cell::Native` discriminant byte and the offset of its `u16` id within
/// the `Cell` (for the generic JIT's built-in identity check).
#[cfg(all(feature = "jit", jit_native))]
pub(crate) fn jit_native_layout() -> (u8, usize) {
    let cell = Cell::Native(0x1234);
    let base = core::ptr::addr_of!(cell) as usize;
    // SAFETY: `cell` is a live, initialized `Cell`; its tag byte (the first, see
    // [`Cell`]) is in bounds and always a valid `u8`.
    #[allow(unsafe_code)]
    let disc = unsafe { *(base as *const u8) };
    let Cell::Native(id) = &cell else {
        unreachable!("just built a Cell::Native")
    };
    (disc, core::ptr::addr_of!(*id) as usize - base)
}

/// The byte layout compiled code reads a typed-array element through
/// (offsets relative to the `Cell`): a `Cell::TypedArray` view's fields, and
/// the `Vec` of the `Cell::Bytes` it views when that store is `Owned`.
#[cfg(all(feature = "jit", jit_native))]
#[derive(Clone, Copy, Debug)]
pub(crate) struct TypedCellLayout {
    /// The `Cell::TypedArray` discriminant byte.
    pub typed_disc: u8,
    /// The view's `buffer` handle's arena index (a `u32`).
    pub buffer_index_off: usize,
    /// The view's `buffer` handle's generation (a `u16`).
    pub buffer_gen_off: usize,
    /// The view's `byte_offset` (a `usize`).
    pub byte_offset_off: usize,
    /// The view's `length` (a `usize`).
    pub length_off: usize,
    /// The view's `kind` (a `u8`).
    pub kind_off: usize,
    /// The view's `shared_tracking` flag (a `bool` byte).
    pub shared_tracking_off: usize,
    /// The view's `immutable` flag (a `bool` byte).
    pub immutable_off: usize,
    /// The `Cell::Bytes` discriminant byte.
    pub bytes_disc: u8,
    /// The `ByteStore` tag byte.
    pub store_tag_off: usize,
    /// The tag of `ByteStore::Owned`.
    pub owned_tag: u8,
    /// An `Owned` store's `Vec` data pointer.
    pub data_ptr_off: usize,
    /// An `Owned` store's `Vec` length.
    pub data_len_off: usize,
    /// The tags of `ByteStore::Shared` and `ByteStore::SharedFixed`.
    pub shared_tag: u8,
    pub shared_fixed_tag: u8,
    /// Where those two variants keep their `Arc<SharedBlock>` pointer.
    pub shared_arc_off: usize,
    pub shared_fixed_arc_off: usize,
    /// The offset from that pointer to the block's `jit` mirror's address
    /// slot ([`SharedBlock`]); `None` when the mirror cannot stand in for an
    /// owned store's `Vec` (the length word more than two words from the
    /// pointer word), so compiled code leaves shared stores to the helpers.
    pub shared_base_off: Option<isize>,
}

/// Derives [`TypedCellLayout`] from real `Cell::TypedArray` and `Cell::Bytes`
/// instances.
#[cfg(all(feature = "jit", jit_native))]
pub(crate) fn jit_typed_layout() -> TypedCellLayout {
    let (index_in_handle, gen_in_handle) = crate::heap::jit_handle_offsets();
    let view = Cell::TypedArray {
        buffer: Handle::from_raw(0x0001_0000_0002),
        array_buffer: Handle::from_raw(0x0001_0000_0003),
        byte_offset: 8,
        length: 4,
        kind: 5,
        shared_tracking: true,
        immutable: true,
    };
    let base = core::ptr::addr_of!(view) as usize;
    // SAFETY: `view` is a live, initialized `Cell`; its tag byte (the first,
    // see [`Cell`]) is in bounds and always a valid `u8`.
    #[allow(unsafe_code)]
    let typed_disc = unsafe { *(base as *const u8) };
    let Cell::TypedArray {
        buffer,
        byte_offset,
        length,
        kind,
        shared_tracking,
        immutable,
        ..
    } = &view
    else {
        unreachable!("just built a Cell::TypedArray")
    };
    let buffer_off = core::ptr::addr_of!(*buffer) as usize - base;
    let byte_offset_off = core::ptr::addr_of!(*byte_offset) as usize - base;
    let length_off = core::ptr::addr_of!(*length) as usize - base;
    let kind_off = core::ptr::addr_of!(*kind) as usize - base;
    let shared_tracking_off = core::ptr::addr_of!(*shared_tracking) as usize - base;
    let immutable_off = core::ptr::addr_of!(*immutable) as usize - base;
    // Capacity 16, length 3: the `Vec`'s three words all differ.
    let mut data = Vec::with_capacity(16);
    data.extend_from_slice(&[1u8, 2, 3]);
    let bytes = Cell::Bytes(ByteStore::Owned(data));
    let bbase = core::ptr::addr_of!(bytes) as usize;
    // SAFETY: as above, for `bytes`.
    #[allow(unsafe_code)]
    let bytes_disc = unsafe { *(bbase as *const u8) };
    let Cell::Bytes(store) = &bytes else {
        unreachable!("just built a Cell::Bytes")
    };
    let store_tag_off = core::ptr::addr_of!(*store) as usize - bbase;
    // SAFETY: `ByteStore` is `repr(u8)`: its first byte is its tag, an
    // initialized `u8`.
    #[allow(unsafe_code)]
    let owned_tag = unsafe { *(core::ptr::addr_of!(*store).cast::<u8>()) };
    let ByteStore::Owned(v) = store else {
        unreachable!("just built an Owned store")
    };
    let vec_base = core::ptr::addr_of!(*v) as usize;
    // The `Vec`'s pointer and length words, found by their values.
    let words: [usize; 3] = {
        // SAFETY: a `Vec` is three initialized `usize` words (asserted).
        assert_eq!(core::mem::size_of::<Vec<u8>>(), 24);
        #[allow(unsafe_code)]
        unsafe {
            core::ptr::read(core::ptr::addr_of!(*v).cast::<[usize; 3]>())
        }
    };
    let ptr_word = words
        .iter()
        .position(|&w| w == v.as_ptr() as usize)
        .expect("a Vec holds its data pointer");
    assert_ne!(v.len(), v.capacity());
    let len_word = words
        .iter()
        .position(|&w| w == v.len())
        .expect("a Vec holds its length");
    let off = vec_base - bbase;
    let block = alloc::sync::Arc::new(SharedBlock::zeroed(1));
    let block_addr = alloc::sync::Arc::as_ptr(&block) as usize;
    let jit_base = block.jit_base_offset();
    // A shared store's tag, the offset of its `Arc` in the cell, and the
    // `Arc`'s pointer word.
    let probe_shared = |cell: &Cell| -> (u8, usize, usize) {
        let cbase = core::ptr::addr_of!(*cell) as usize;
        // SAFETY: as above.
        #[allow(unsafe_code)]
        let tag = unsafe { *((cbase + store_tag_off) as *const u8) };
        let arc = match cell {
            Cell::Bytes(ByteStore::Shared(a) | ByteStore::SharedFixed(a, _)) => a,
            _ => unreachable!("just built a shared store"),
        };
        assert_eq!(
            core::mem::size_of::<alloc::sync::Arc<SharedBlock>>(),
            8,
            "an Arc is one pointer word"
        );
        // SAFETY: an `Arc` is one initialized pointer-sized word (asserted),
        // read as the address it holds.
        #[allow(unsafe_code)]
        let word = unsafe { core::ptr::read(core::ptr::addr_of!(*arc).cast::<usize>()) };
        (tag, core::ptr::addr_of!(*arc) as usize - cbase, word)
    };
    let shared = Cell::Bytes(ByteStore::Shared(block.clone()));
    let fixed = Cell::Bytes(ByteStore::SharedFixed(block.clone(), 1));
    let (shared_tag, shared_arc_off, word) = probe_shared(&shared);
    let (shared_fixed_tag, shared_fixed_arc_off, word2) = probe_shared(&fixed);
    assert_eq!(word, word2, "both variants hold the same Arc pointer");
    assert_ne!(shared_tag, owned_tag, "store tags differ");
    assert_ne!(shared_fixed_tag, owned_tag, "store tags differ");
    assert_ne!(shared_fixed_tag, shared_tag, "store tags differ");
    // The `Arc`'s word points a fixed distance before (or at) the block.
    let to_block = block_addr.wrapping_sub(word) as isize;
    let gap = (len_word as isize - ptr_word as isize).unsigned_abs();
    let shared_base_off = (gap <= shared::JIT_BASE && (0..4096).contains(&to_block))
        .then_some(to_block + jit_base as isize);
    drop((shared, fixed));
    TypedCellLayout {
        typed_disc,
        buffer_index_off: buffer_off + index_in_handle,
        buffer_gen_off: buffer_off + gen_in_handle,
        byte_offset_off,
        length_off,
        kind_off,
        shared_tracking_off,
        immutable_off,
        bytes_disc,
        store_tag_off,
        owned_tag,
        data_ptr_off: off + 8 * ptr_word,
        data_len_off: off + 8 * len_word,
        shared_tag,
        shared_fixed_tag,
        shared_arc_off,
        shared_fixed_arc_off,
        shared_base_off,
    }
}

/// What compiled code's inline `Map`/`Set` lookup (`crate::jit::coll`)
/// reads of a `Cell::Collection`, as offsets from the cell.
#[cfg(all(feature = "jit", jit_native))]
#[derive(Clone, Copy, Debug)]
pub(crate) struct CollCellLayout {
    /// The `Cell::Collection` discriminant byte.
    pub disc: u8,
    /// The `is_set`, `is_weak` and `default_proto` flags (`bool` bytes).
    pub is_set_off: usize,
    pub is_weak_off: usize,
    pub default_proto_off: usize,
    /// The entries `Vec`'s data pointer, length and capacity.
    pub entries_ptr_off: usize,
    pub entries_len_off: usize,
    pub entries_cap_off: usize,
    /// The `live` count (a `u32`).
    pub live_off: usize,
    /// The `index` word (`Option<Box<_>>`: zero for `None`).
    pub index_off: usize,
    /// The compaction `epoch` (a `u32`).
    pub epoch_off: usize,
    /// One entry's size, and its key's and value's offsets in it.
    pub entry_size: usize,
    pub entry_key_off: usize,
    pub entry_val_off: usize,
}

/// Derives [`CollCellLayout`] from a real `Cell::Collection`.
#[cfg(all(feature = "jit", jit_native))]
pub(crate) fn jit_coll_layout() -> CollCellLayout {
    let mut entries = Vec::with_capacity(16);
    entries.push((NanBox::number(1.0), NanBox::number(2.0)));
    entries.push((NanBox::number(3.0), NanBox::number(4.0)));
    entries.push((NanBox::number(5.0), NanBox::number(6.0)));
    let cell = Cell::Collection {
        is_set: true,
        is_weak: false,
        default_proto: 0,
        entries,
        live: 3,
        iters: 0,
        epoch: 0,
        remaps: None,
        index: Some(alloc::boxed::Box::new(
            crate::realm::CollIndex::with_capacity(1),
        )),
    };
    let base = core::ptr::addr_of!(cell) as usize;
    // SAFETY: as `jit_cell_layout`'s: the live cell's tag byte.
    #[allow(unsafe_code)]
    let disc = unsafe { *(base as *const u8) };
    let Cell::Collection {
        is_set,
        is_weak,
        default_proto,
        entries,
        live,
        index,
        epoch,
        ..
    } = &cell
    else {
        unreachable!("just built a Cell::Collection")
    };
    let off = |p: usize| p - base;
    let vec_base = core::ptr::addr_of!(*entries) as usize;
    assert_eq!(core::mem::size_of::<Vec<(NanBox, NanBox)>>(), 24);
    // SAFETY: a `Vec` is three initialized `usize` words (asserted).
    #[allow(unsafe_code)]
    let words: [usize; 3] = unsafe { core::ptr::read(vec_base as *const [usize; 3]) };
    let ptr_word = words
        .iter()
        .position(|&w| w == entries.as_ptr() as usize)
        .expect("a Vec holds its data pointer");
    assert_ne!(entries.len(), entries.capacity());
    let len_word = words
        .iter()
        .position(|&w| w == entries.len())
        .expect("a Vec holds its length");
    let cap_word = words
        .iter()
        .position(|&w| w == entries.capacity())
        .expect("a Vec holds its capacity");
    assert!(ptr_word != cap_word && len_word != cap_word);
    assert_eq!(core::mem::size_of_val(live), 4);
    let index_at = core::ptr::addr_of!(*index) as usize;
    assert_eq!(
        core::mem::size_of::<Option<alloc::boxed::Box<crate::realm::CollIndex>>>(),
        8
    );
    // SAFETY: the `Option<Box<_>>` is one initialized word (asserted).
    #[allow(unsafe_code)]
    let index_word = unsafe { *(index_at as *const usize) };
    assert_eq!(
        index_word,
        index
            .as_deref()
            .map_or(0, |b| core::ptr::addr_of!(*b) as usize),
        "an index's word is its box's address"
    );
    let e0 = &entries[0];
    let ebase = core::ptr::addr_of!(*e0) as usize;
    CollCellLayout {
        disc,
        is_set_off: off(core::ptr::addr_of!(*is_set) as usize),
        is_weak_off: off(core::ptr::addr_of!(*is_weak) as usize),
        default_proto_off: off(core::ptr::addr_of!(*default_proto) as usize),
        entries_ptr_off: off(vec_base) + 8 * ptr_word,
        entries_len_off: off(vec_base) + 8 * len_word,
        entries_cap_off: off(vec_base) + 8 * cap_word,
        live_off: off(core::ptr::addr_of!(*live) as usize),
        index_off: off(index_at),
        epoch_off: {
            assert_eq!(core::mem::size_of_val(epoch), 4);
            off(core::ptr::addr_of!(*epoch) as usize)
        },
        entry_size: core::mem::size_of::<(NanBox, NanBox)>(),
        entry_key_off: core::ptr::addr_of!(e0.0) as usize - ebase,
        entry_val_off: core::ptr::addr_of!(e0.1) as usize - ebase,
    }
}

/// `Cell::Str`'s tag byte and the offset of its rope in the cell.
#[cfg(all(feature = "jit", jit_native))]
pub(crate) fn jit_str_layout() -> (u8, usize) {
    let cell = Cell::Str(crate::rope::Rope::from("s"));
    let base = core::ptr::addr_of!(cell) as usize;
    // SAFETY: as `jit_cell_layout`'s: the live cell's tag byte.
    #[allow(unsafe_code)]
    let disc = unsafe { *(base as *const u8) };
    let off = match &cell {
        Cell::Str(r) => core::ptr::addr_of!(*r) as usize - base,
        _ => unreachable!("just built a Cell::Str"),
    };
    (disc, off)
}

/// Derives [`CellLayout`] from real `Cell::Object` and `Cell::Array` instances.
#[cfg(all(feature = "jit", jit_native))]
pub(crate) fn jit_cell_layout() -> CellLayout {
    let cell = Cell::Object(Object::new(crate::shape::Shape::root()));
    let base = core::ptr::addr_of!(cell) as usize;
    // SAFETY: `cell` is a live, initialized `Cell`; its tag byte (the first, see
    // [`Cell`]) is in bounds and always a valid `u8`.
    #[allow(unsafe_code)]
    let object_disc = unsafe { *(base as *const u8) };
    let object_off = match &cell {
        Cell::Object(o) => core::ptr::addr_of!(*o) as usize - base,
        _ => unreachable!("just built a Cell::Object"),
    };
    // A populated `Cell::Array` (a few elements so the inner `Vec` is a real,
    // heap-backed allocation) to probe the Array discriminant + payload offset.
    let arr = Cell::Array(ArrayElems::from(alloc::vec![
        NanBox::number(1.0),
        NanBox::number(2.0),
        NanBox::number(3.0)
    ]));
    let arr_base = core::ptr::addr_of!(arr) as usize;
    // SAFETY: `arr` is a live, initialized `Cell`; its tag byte (the first, see
    // [`Cell`]) is in bounds and always a valid `u8`.
    #[allow(unsafe_code)]
    let array_disc = unsafe { *(arr_base as *const u8) };
    let (array_vec_off, array_side_off, array_proto_set_off) = match &arr {
        Cell::Array(v) => (
            core::ptr::addr_of!(v.elems) as usize - arr_base,
            core::ptr::addr_of!(v.side) as usize - arr_base,
            core::ptr::addr_of!(v.proto_set) as usize - arr_base,
        ),
        _ => unreachable!("just built a Cell::Array"),
    };
    // An inline one, for the inline storage and its empty `Vec`.
    let small = Cell::Array(ArrayElems::from_slice(&[NanBox::number(1.0)]));
    let small_base = core::ptr::addr_of!(small) as usize;
    let Cell::Array(v) = &small else {
        unreachable!("just built a Cell::Array")
    };
    assert!(v.is_inline(), "a one-element array is inline");
    assert_eq!(
        core::ptr::addr_of!(v.elems) as usize - small_base,
        array_vec_off
    );
    assert_eq!(core::mem::size_of::<Vec<NanBox>>(), 24);
    // SAFETY: a `Vec` is exactly three `u64`-sized words (asserted above), all
    // initialized; this copies them out.
    #[allow(unsafe_code)]
    let array_empty_vec =
        unsafe { core::ptr::read(core::ptr::addr_of!(v.elems).cast::<[u64; 3]>()) };
    let array_inline_len_off = core::ptr::addr_of!(v.inline_len) as usize - small_base;
    let array_inline_off = core::ptr::addr_of!(v.inline) as usize - small_base;
    CellLayout {
        object_disc,
        object_off,
        array_disc,
        array_vec_off,
        array_side_off,
        array_proto_set_off,
        array_inline_len_off,
        array_inline_off,
        array_empty_vec,
    }
}

impl Cell {
    /// An exact copy of this cell for a forked realm (the realm boot
    /// template, `Realm::fork`): handles are copied as they are (the fork keeps
    /// every slot index), shared immutable parts (`Rc` shapes, rope nodes,
    /// regex sources) are shared, and per-cell caches (a collection's lookup
    /// index, a regex's compiled program) are left to be rebuilt. `None` for a
    /// cell that holds per-runtime state no copy may share — a direct-`eval`
    /// scope, an embedder function, a suspended frame, a promise, a byte
    /// store — so the fork is refused rather than made wrong.
    #[must_use]
    pub fn try_clone(&self) -> Option<Cell> {
        Some(match self {
            Cell::Object(o) => Cell::Object(o.clone()),
            Cell::Str(r) => Cell::Str(r.clone()),
            Cell::Array(a) => Cell::Array(a.clone()),
            Cell::Box(v) => Cell::Box(*v),
            Cell::TypedArray {
                buffer,
                array_buffer,
                byte_offset,
                length,
                kind,
                shared_tracking,
                immutable,
            } => Cell::TypedArray {
                buffer: *buffer,
                array_buffer: *array_buffer,
                byte_offset: *byte_offset,
                length: *length,
                kind: *kind,
                shared_tracking: *shared_tracking,
                immutable: *immutable,
            },
            Cell::VmFunction {
                func,
                owes_proto,
                realm,
                captures,
            } => Cell::VmFunction {
                func: *func,
                owes_proto: *owes_proto,
                realm: *realm,
                captures: captures.clone(),
            },
            Cell::Native(id) => Cell::Native(*id),
            Cell::BoundNative { id, target, entry } => Cell::BoundNative {
                id: *id,
                target: *target,
                entry: *entry,
            },
            Cell::Date(ms) => Cell::Date(*ms),
            Cell::TemporalData(d) => Cell::TemporalData(alloc::rc::Rc::clone(d)),
            Cell::RegExp {
                source,
                flags,
                last_index,
                ..
            } => Cell::RegExp {
                source: alloc::rc::Rc::clone(source),
                flags: alloc::rc::Rc::clone(flags),
                last_index: *last_index,
                #[cfg(feature = "regex")]
                compiled: core::cell::RefCell::new(None),
            },
            Cell::Collection {
                is_set,
                is_weak,
                default_proto,
                entries,
                live,
                iters,
                epoch,
                remaps,
                ..
            } => Cell::Collection {
                is_set: *is_set,
                is_weak: *is_weak,
                default_proto: *default_proto,
                entries: entries.clone(),
                live: *live,
                iters: *iters,
                epoch: *epoch,
                remaps: remaps.clone(),
                index: None,
            },
            Cell::Symbol { description, id } => Cell::Symbol {
                description: description.clone(),
                id: *id,
            },
            Cell::BigInt(n) => Cell::BigInt(n.clone()),
            Cell::Proxy {
                target,
                handler,
                revoked,
            } => Cell::Proxy {
                target: *target,
                handler: *handler,
                revoked: *revoked,
            },
            Cell::Bytes(_) | Cell::Env(_) | Cell::HostFn(_) | Cell::Promise(_) | Cell::Frame(_) => {
                return None;
            }
        })
    }

    /// The object, if this cell is one.
    #[must_use]
    pub fn as_object(&self) -> Option<&Object> {
        match self {
            Cell::Object(o) => Some(o),
            _ => None,
        }
    }

    /// The object mutably, if this cell is one.
    pub fn as_object_mut(&mut self) -> Option<&mut Object> {
        match self {
            Cell::Object(o) => Some(o),
            _ => None,
        }
    }

    /// The string, if this cell is one.
    #[must_use]
    pub fn as_str(&self) -> Option<&Rope> {
        match self {
            Cell::Str(s) => Some(s),
            _ => None,
        }
    }

    /// The array elements, if this cell is one.
    #[must_use]
    #[inline]
    pub fn as_array(&self) -> Option<&[NanBox]> {
        match self {
            Cell::Array(a) => Some(a),
            _ => None,
        }
    }

    /// The array elements mutably, if this cell is one.
    /// Where an append to this cell's references starts (for
    /// `Heap::get_mut_append`): an array's element count, a collection's
    /// entry count; `0` (everything) for any other kind.
    #[must_use]
    pub fn ref_len(&self) -> usize {
        match self {
            Cell::Array(a) => a.len(),
            Cell::Collection { entries, .. } => entries.len(),
            _ => 0,
        }
    }

    pub fn as_array_mut(&mut self) -> Option<&mut ArrayElems> {
        match self {
            Cell::Array(a) => Some(a),
            _ => None,
        }
    }

    /// [`Self::as_array_mut`] for an array that has never had side-table
    /// state ([`ArrayElems::has_side_state`]).
    pub fn as_array_mut_plain(&mut self) -> Option<&mut ArrayElems> {
        match self {
            Cell::Array(a) if !a.has_side_state() => Some(a),
            _ => None,
        }
    }

    /// The raw bytes, if this cell is a byte store.
    #[must_use]
    pub fn as_bytes(&self) -> Option<BytesRef<'_>> {
        match self {
            Cell::Bytes(b) => Some(b.view()),
            _ => None,
        }
    }

    /// The byte store mutably, if this cell is one (for in-place writes/resize).
    pub fn as_byte_store_mut(&mut self) -> Option<&mut ByteStore> {
        match self {
            Cell::Bytes(b) => Some(b),
            _ => None,
        }
    }

    /// The typed-array view `(buffer, byte_offset, length, kind)`, if this is one.
    /// `buffer` is the backing *bytes* cell (for element access); use
    /// [`Cell::typed_array_object`] for the `[[ViewedArrayBuffer]]` object.
    #[must_use]
    pub fn as_typed_array(&self) -> Option<(Handle, usize, usize, u8)> {
        match self {
            Cell::TypedArray {
                buffer,
                byte_offset,
                length,
                kind,
                ..
            } => Some((*buffer, *byte_offset, *length, *kind)),
            _ => None,
        }
    }

    /// Whether this is a typed-array view over an immutable buffer (see
    /// [`Cell::TypedArray`]'s `immutable`).
    #[must_use]
    #[inline]
    pub fn typed_immutable(&self) -> bool {
        matches!(
            self,
            Cell::TypedArray {
                immutable: true,
                ..
            }
        )
    }

    /// The `[[ViewedArrayBuffer]]` object handle of this view, if it is one.
    #[must_use]
    pub fn typed_array_object(&self) -> Option<Handle> {
        match self {
            Cell::TypedArray { array_buffer, .. } => Some(*array_buffer),
            _ => None,
        }
    }

    /// The host environment, if this cell is a VM-held [`Cell::Env`].
    #[must_use]
    pub fn as_env(&self) -> Option<&Scope> {
        match self {
            Cell::Env(env) => Some(env),
            _ => None,
        }
    }

    /// The built-in id, if this cell is a native function.
    #[must_use]
    pub fn as_native(&self) -> Option<u16> {
        match self {
            Cell::Native(id) => Some(*id),
            _ => None,
        }
    }

    /// The `(id, target)` if this cell is a bound native function.
    #[must_use]
    pub fn as_bound_native(&self) -> Option<(u16, Handle)> {
        match self {
            Cell::BoundNative { id, target, .. } => Some((*id, *target)),
            _ => None,
        }
    }

    /// The `(id, entry)` if this cell is a bound native function (see the
    /// `entry` of [`Cell::BoundNative`]).
    #[must_use]
    #[inline]
    pub fn as_bound_entry(&self) -> Option<(u16, u16)> {
        match self {
            Cell::BoundNative { id, entry, .. } => Some((*id, *entry)),
            _ => None,
        }
    }

    /// The promise state, if this cell is a promise.
    #[must_use]
    pub fn as_promise(&self) -> Option<&PromiseState> {
        match self {
            Cell::Promise(p) => Some(p),
            _ => None,
        }
    }

    /// The promise state, mutably, if this cell is a promise.
    pub fn as_promise_mut(&mut self) -> Option<&mut PromiseState> {
        match self {
            Cell::Promise(p) => Some(p),
            _ => None,
        }
    }

    /// The timestamp (ms since epoch), if this cell is a `Date`.
    #[must_use]
    pub fn as_date(&self) -> Option<f64> {
        match self {
            Cell::Date(ms) => Some(*ms),
            _ => None,
        }
    }

    /// The `Temporal.*` internal-slot record, if this cell is the Temporal data
    /// carrier (the hidden-slot cell, never a user-visible instance).
    #[must_use]
    pub fn as_temporal(&self) -> Option<&alloc::rc::Rc<crate::temporal_iso::TemporalData>> {
        match self {
            Cell::TemporalData(t) => Some(t),
            _ => None,
        }
    }

    /// The `(source, flags)` if this cell is a `RegExp` — the source as WTF-8
    /// bytes (lossless; see [`Cell::RegExp`]).
    #[must_use]
    pub fn as_regexp(&self) -> Option<(&[u8], &str)> {
        match self {
            Cell::RegExp { source, flags, .. } => Some((source, flags)),
            _ => None,
        }
    }

    /// The `(is_set, entries)` of a collection, mutably.
    pub fn as_collection_mut(&mut self) -> Option<(bool, &mut Vec<(NanBox, NanBox)>)> {
        match self {
            Cell::Collection {
                is_set, entries, ..
            } => Some((*is_set, entries)),
            _ => None,
        }
    }

    /// The `(is_set, entries)` of a collection.
    #[must_use]
    pub fn as_collection(&self) -> Option<(bool, &[(NanBox, NanBox)])> {
        match self {
            Cell::Collection {
                is_set, entries, ..
            } => Some((*is_set, entries)),
            _ => None,
        }
    }

    /// The `typeof` string for this reference value (`"string"` for strings,
    /// `"function"` for functions, `"object"` for objects and arrays — JS has no
    /// array primitive type).
    #[must_use]
    pub fn type_of(&self) -> &'static str {
        match self {
            Cell::Str(_) => "string",
            Cell::VmFunction { .. }
            | Cell::Native(_)
            | Cell::HostFn(_)
            | Cell::BoundNative { .. } => "function",
            Cell::Symbol { .. } => "symbol",
            Cell::BigInt(_) => "bigint",
            Cell::Object(_)
            | Cell::Array(_)
            | Cell::TypedArray { .. }
            | Cell::Collection { .. }
            | Cell::Promise(_)
            | Cell::Date(_)
            | Cell::RegExp { .. }
            | Cell::Proxy { .. } => "object",
            // An internal byte backing store, or a Temporal data carrier, is never
            // a user-visible value; it is reached only through its owning object.
            Cell::Bytes(_)
            | Cell::TemporalData(_)
            | Cell::Env(_)
            | Cell::Box(_)
            | Cell::Frame(_) => "object",
        }
    }

    /// The `(description, id)` of this symbol, if it is one.
    #[must_use]
    pub fn as_symbol(&self) -> Option<(&str, u64)> {
        match self {
            Cell::Symbol { description, id } => Some((description, *id)),
            _ => None,
        }
    }

    /// The host-function registry index, if this cell is a host function.
    #[must_use]
    pub fn as_host_fn(&self) -> Option<u32> {
        match self {
            Cell::HostFn(id) => Some(*id),
            _ => None,
        }
    }

    /// The value if this cell is a `BigInt`.
    #[must_use]
    pub fn as_bigint(&self) -> Option<&crate::bignum::BigInt> {
        match self {
            Cell::BigInt(n) => Some(n),
            _ => None,
        }
    }

    /// The `(target, handler)` if this cell is a `Proxy`.
    #[must_use]
    pub fn as_proxy(&self) -> Option<(Handle, Handle)> {
        match self {
            Cell::Proxy {
                target, handler, ..
            } => Some((*target, *handler)),
            _ => None,
        }
    }

    /// Whether this proxy has been revoked, if it is a proxy.
    #[must_use]
    pub fn proxy_revoked(&self) -> Option<bool> {
        match self {
            Cell::Proxy { revoked, .. } => Some(*revoked),
            _ => None,
        }
    }

    /// Marks this proxy revoked (no-op if not a proxy).
    pub fn revoke_proxy(&mut self) {
        if let Cell::Proxy { revoked, .. } = self {
            *revoked = true;
        }
    }
}

/// Whether the sweep drops a BigInt cell's value in place (see
/// `Trace::release_in` for [`Cell`]; `KATAAN_BIGINT_RELEASE=0` turns it
/// off, read once per process).
fn bigint_release_on() -> bool {
    #[cfg(feature = "std")]
    {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("KATAAN_BIGINT_RELEASE").is_none_or(|v| v != "0"))
    }
    #[cfg(not(feature = "std"))]
    {
        true
    }
}

/// The full drop of a swept cell of one of the less common kinds — out of
/// the sweep loop.
#[cold]
#[inline(never)]
fn release_cold(cell: Cell) {
    drop(cell);
}

/// [`Trace::release`] of a swept cell that is not a plain object. The cells
/// that own no heap memory are forgotten outright (their drop glue would do
/// nothing); arrays, closures and strings release their one owned part; the
/// rest take the full drop glue, further out of line.
#[inline(never)]
fn release_rest(cell: Cell) {
    match cell {
        // (Arrays, closures and the plain-data kinds reach here by
        // `release` alone: the sweep's `release_in` frees them inline.)
        Cell::Array(a) => drop(a),
        Cell::VmFunction { captures, .. } => drop(captures),
        Cell::Str(s) => drop(s),
        // Plain data (numbers, ids and handles): nothing to drop.
        plain @ (Cell::Box(_)
        | Cell::Native(_)
        | Cell::HostFn(_)
        | Cell::BoundNative { .. }
        | Cell::Date(_)
        | Cell::TypedArray { .. }
        | Cell::Proxy { .. }) => core::mem::forget(plain),
        other => release_cold(other),
    }
}

impl Trace for Cell {
    fn weight(&self) -> usize {
        1 + match self {
            Cell::Object(o) => o.slot_count(),
            Cell::Array(elems) => elems.len(),
            Cell::Collection { entries, .. } => entries.len(),
            Cell::Frame(f) => f.regs.len(),
            _ => 0,
        }
    }

    /// A host environment's bindings (`Rc<RefCell<…>>` scopes, shared with
    /// the interpreter's environment chain) change through a shared borrow of
    /// the cell. (A promise's state is inline and changes only through
    /// `Heap::get_mut`, which is the write barrier.)
    fn interior_mutable(&self) -> bool {
        matches!(self, Cell::Env(_))
    }

    #[inline(always)]
    fn release(self, pool: &mut crate::object::ExtraPool) {
        match self {
            Cell::Object(o) => o.release(pool),
            other => release_rest(other),
        }
    }

    /// Inlined into the sweep loop: the plain object and the array, by far
    /// the most common swept kinds, are each recognized by one compare of
    /// the tag byte and released inline; every other kind goes out of line
    /// to [`release_rest`]. The array's one owned part, its element vector,
    /// is moved out where it lies, and what is left of the cell (owning
    /// nothing) forgotten: moving a cell out on more than one path makes
    /// the compiler copy all of it, and one three-arm `match` computes the
    /// full discriminant (the object's tag is a niche) rather than compare
    /// the tag byte.
    ///
    /// The kinds that own nothing out of line — a captured variable's box,
    /// a closure whose captures are inline, the plain-data natives — are
    /// recognized where they lie and vacated outright: moving a cell out to
    /// hand it to an out-of-line function copies all of it, which cost more
    /// than everything else a dead closure's sweep does.
    #[inline(always)]
    fn release_in(place: &mut Option<Self>, pool: &mut crate::object::ExtraPool) {
        // The plain object first: by far the most common, and its test is
        // one compare of the tag byte.
        if let Some(Cell::Object(_)) = place {
            match place.take() {
                Some(Cell::Object(o)) => o.release(pool),
                // (Not reached: just tested. Forgotten, not dropped, so no
                // path needs the whole cell moved out.)
                other => core::mem::forget(other),
            }
            return;
        }
        // A string: its rope released where it lies (moving the whole cell
        // out to the out-of-line path cost a 64-byte copy and a call).
        if let Some(Cell::Str(s)) = place {
            pool.note_swept(s.len() / 8);
            match place.take() {
                Some(Cell::Str(s)) => drop(s),
                // (Not reached: just tested.)
                other => core::mem::forget(other),
            }
            return;
        }
        match place {
            Some(Cell::Array(elems)) => {
                // `ArrayElems` owns nothing else (and has no `Drop` of its own).
                if elems.elems.capacity() != 0 {
                    let elems = core::mem::take(&mut elems.elems);
                    pool.note_swept(elems.capacity());
                    drop(elems);
                }
                // Elements inline (or none, or just moved out): nothing owned.
                core::mem::forget(place.take());
                return;
            }
            // A BigInt (often a small one, owning nothing): its value
            // dropped where it lies, not the whole cell moved out of line
            // (`KATAAN_BIGINT_RELEASE=0` takes the full drop glue).
            Some(Cell::BigInt(b)) if bigint_release_on() => {
                drop(core::mem::replace(b, crate::bignum::BigInt::zero()));
                core::mem::forget(place.take());
                return;
            }
            Some(Cell::VmFunction { captures, .. }) => {
                // `Captures` owns its `Vec` alone (and has no `Drop` of its own).
                if captures.elems.capacity() != 0 {
                    drop(core::mem::take(&mut captures.elems));
                }
                core::mem::forget(place.take());
                return;
            }
            // Plain data (numbers, ids and handles): nothing to drop.
            Some(
                Cell::Box(_)
                | Cell::Native(_)
                | Cell::HostFn(_)
                | Cell::BoundNative { .. }
                | Cell::Date(_)
                | Cell::TypedArray { .. }
                | Cell::Proxy { .. },
            ) => {
                core::mem::forget(place.take());
                return;
            }
            _ => {}
        }
        if let Some(other) = place.take() {
            release_rest(other);
        }
    }

    fn trace(&self, visit: &mut dyn FnMut(Handle)) {
        self.trace_each(visit);
    }

    /// A weak collection's keys and values (see `trace_each`).
    fn trace_weak<F: FnMut(Handle)>(&self, mut visit: F) {
        if let Cell::Collection {
            is_weak: true,
            entries,
            ..
        } = self
        {
            for (k, v) in entries {
                if let Some(raw) = k.as_handle() {
                    visit(Handle::from_raw(raw));
                }
                if let Some(raw) = v.as_handle() {
                    visit(Handle::from_raw(raw));
                }
            }
        }
    }

    /// An array's elements and a collection's entries from `from` on (each
    /// owns no other handle); anything else whole.
    fn trace_tail<F: FnMut(Handle)>(&self, from: usize, mut visit: F) {
        match self {
            Cell::Array(elems) => {
                for e in elems.get(from..).unwrap_or(&[]) {
                    if let Some(raw) = e.as_handle() {
                        visit(Handle::from_raw(raw));
                    }
                }
            }
            // (A weak collection's entries are ephemerons: `trace_weak`.)
            Cell::Collection { is_weak: true, .. } => {}
            Cell::Collection { entries, .. } => {
                for (k, v) in entries.get(from..).unwrap_or(&[]) {
                    if let Some(raw) = k.as_handle() {
                        visit(Handle::from_raw(raw));
                    }
                    if let Some(raw) = v.as_handle() {
                        visit(Handle::from_raw(raw));
                    }
                }
            }
            _ => self.trace_each(visit),
        }
    }

    fn trace_head<F: FnMut(Handle)>(&self, to: usize, mut visit: F) {
        match self {
            Cell::Array(elems) => {
                for e in &elems[..to.min(elems.len())] {
                    if let Some(raw) = e.as_handle() {
                        visit(Handle::from_raw(raw));
                    }
                }
            }
            Cell::Collection { is_weak: true, .. } => {}
            Cell::Collection { entries, .. } => {
                for (k, v) in &entries[..to.min(entries.len())] {
                    if let Some(raw) = k.as_handle() {
                        visit(Handle::from_raw(raw));
                    }
                    if let Some(raw) = v.as_handle() {
                        visit(Handle::from_raw(raw));
                    }
                }
            }
            _ => {}
        }
    }

    fn trace_each<F: FnMut(Handle)>(&self, mut visit: F) {
        match self {
            Cell::Object(o) => o.trace_handles(&mut visit),
            Cell::Array(elems) => {
                for e in elems {
                    if let Some(raw) = e.as_handle() {
                        visit(Handle::from_raw(raw));
                    }
                }
            }
            // A binding cell keeps its value alive.
            Cell::Box(v) => {
                if let Some(raw) = v.as_handle() {
                    visit(Handle::from_raw(raw));
                }
            }
            // A VM-held host environment keeps its bindings alive.
            Cell::Env(env) => env.for_each_handle(&mut visit),
            // A suspended frame keeps its registers (and promise, resume
            // reactions, callee) alive.
            Cell::Frame(f) => {
                for v in f.values() {
                    if let Some(raw) = v.as_handle() {
                        visit(Handle::from_raw(raw));
                    }
                }
            }
            // A VM closure keeps its captured cells alive.
            Cell::VmFunction { captures, .. } => {
                for c in captures {
                    if let Some(raw) = c.as_handle() {
                        visit(Handle::from_raw(raw));
                    }
                }
            }
            // A `WeakMap` / `WeakSet` holds its entries weakly: a value
            // lives while its key does, which the realm's ephemeron pass
            // decides (`Realm::collect_with`; see `trace_weak`).
            Cell::Collection { is_weak: true, .. } => {}
            // A collection's keys and values are reachable.
            Cell::Collection { entries, .. } => {
                for (k, v) in entries {
                    if let Some(raw) = k.as_handle() {
                        visit(Handle::from_raw(raw));
                    }
                    if let Some(raw) = v.as_handle() {
                        visit(Handle::from_raw(raw));
                    }
                }
            }
            // A promise keeps its value and reaction handlers reachable.
            Cell::Promise(s) => {
                if let Some(raw) = s.value.as_handle() {
                    visit(Handle::from_raw(raw));
                }
                for r in &s.reactions {
                    for h in [r.on_fulfilled, r.on_rejected] {
                        if let Some(raw) = h.as_handle() {
                            visit(Handle::from_raw(raw));
                        }
                    }
                    visit(r.result);
                    if let Some(raw) = r.ctx.as_handle() {
                        visit(Handle::from_raw(raw));
                    }
                    if let Some((a, b)) = r.cap {
                        for h in [a, b] {
                            if let Some(raw) = h.as_handle() {
                                visit(Handle::from_raw(raw));
                            }
                        }
                    }
                }
            }
            // A typed-array view keeps its backing bytes and its viewed
            // ArrayBuffer object reachable.
            Cell::TypedArray {
                buffer,
                array_buffer,
                ..
            } => {
                visit(*buffer);
                visit(*array_buffer);
            }
            // A bound native keeps its target reachable.
            Cell::BoundNative { target, .. } => visit(*target),
            // A proxy keeps its target and handler reachable.
            Cell::Proxy {
                target, handler, ..
            } => {
                visit(*target);
                visit(*handler);
            }
            // Strings, native functions, dates, regexes, and raw byte stores
            // reference no handles.
            Cell::Str(_)
            | Cell::Native(_)
            | Cell::HostFn(_)
            | Cell::Date(_)
            | Cell::TemporalData(_)
            | Cell::RegExp { .. }
            | Cell::Symbol { .. }
            | Cell::BigInt(_)
            | Cell::Bytes(_) => {}
        }
    }
}

impl crate::gc::Relocate for Cell {
    fn relocate(&mut self, forward: &dyn Fn(Handle) -> Handle) {
        // Rewrites a handle-bearing value through `forward` (no-op otherwise).
        let fwd = |v: &mut NanBox| {
            if let Some(raw) = v.as_handle() {
                *v = NanBox::handle(forward(Handle::from_raw(raw)).to_raw());
            }
        };
        match self {
            Cell::Object(o) => o.relocate_handles(forward),
            Cell::Array(elems) => elems.iter_mut().for_each(fwd),
            Cell::Box(v) => fwd(v),
            Cell::Frame(f) => f.values_mut().for_each(fwd),
            Cell::Env(env) => env.relocate_handles(forward),
            Cell::VmFunction { captures, .. } => captures.iter_mut().for_each(fwd),
            Cell::Collection { entries, index, .. } => {
                for (k, v) in entries {
                    fwd(k);
                    fwd(v);
                }
                // Object/symbol keys hash by their raw handle, which relocation
                // has just rewritten — drop the index so it is rebuilt.
                *index = None;
            }
            Cell::Promise(s) => {
                fwd(&mut s.value);
                for r in &mut s.reactions {
                    fwd(&mut r.on_fulfilled);
                    fwd(&mut r.on_rejected);
                    r.result = forward(r.result);
                    fwd(&mut r.ctx);
                    if let Some((a, b)) = &mut r.cap {
                        fwd(a);
                        fwd(b);
                    }
                }
            }
            Cell::TypedArray {
                buffer,
                array_buffer,
                ..
            } => {
                *buffer = forward(*buffer);
                *array_buffer = forward(*array_buffer);
            }
            Cell::BoundNative { target, .. } => *target = forward(*target),
            Cell::Proxy {
                target, handler, ..
            } => {
                *target = forward(*target);
                *handler = forward(*handler);
            }
            Cell::Str(_)
            | Cell::Native(_)
            | Cell::HostFn(_)
            | Cell::Date(_)
            | Cell::TemporalData(_)
            | Cell::RegExp { .. }
            | Cell::Symbol { .. }
            | Cell::BigInt(_)
            | Cell::Bytes(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::heap::Heap;
    use crate::shape::Shape;
    use alloc::rc::Rc;

    #[test]
    fn queue_mode_shifts_without_moving() {
        let n = |x: usize| NanBox::number(x as f64);
        let mut a = ArrayElems::from((0..40).map(n).collect::<Vec<_>>());
        assert!(!a.is_queue());
        let mut want: alloc::collections::VecDeque<NanBox> = (0..40).map(n).collect();
        for i in 0..200 {
            assert_eq!(
                a.shift_front().map(NanBox::to_bits),
                want.pop_front().map(NanBox::to_bits)
            );
            if i % 3 == 0 {
                a.push_back(n(100 + i));
                want.push_back(n(100 + i));
            }
            if i == 5 {
                assert!(a.is_queue() && a.has_side_state() && !a.is_inline());
            }
            assert_eq!(a.len(), want.len());
            let got: Vec<u64> = a.iter().map(|v| v.to_bits()).collect();
            let exp: Vec<u64> = want.iter().map(|v| v.to_bits()).collect();
            assert_eq!(got, exp);
        }
        assert!(a.shift_front().is_none());
        // Leaving queue mode keeps the elements.
        let mut b = ArrayElems::from((0..20).map(n).collect::<Vec<_>>());
        b.shift_front();
        b.shift_front();
        assert!(b.is_queue());
        b.as_mut_slice()[0] = n(99);
        assert_eq!(b.pop_back().map(NanBox::to_bits), Some(n(19).to_bits()));
        b.vec_mut().insert(1, n(7));
        assert!(!b.is_queue());
        let got: Vec<u64> = b.iter().map(|v| v.to_bits()).collect();
        let mut exp: Vec<u64> = (2..19).map(|i| n(i).to_bits()).collect();
        exp[0] = n(99).to_bits();
        exp.insert(1, n(7).to_bits());
        assert_eq!(got, exp);
        assert_eq!(b.clone().into_vec().len(), 18);
    }

    #[test]
    fn accessors_select_the_right_kind() {
        let obj = Cell::Object(Object::new(Shape::root()));
        assert!(obj.as_object().is_some());
        assert!(obj.as_str().is_none());
        assert!(obj.as_array().is_none());
        assert_eq!(obj.type_of(), "object");

        let s = Cell::Str(Rope::from("hi"));
        assert_eq!(s.as_str().map(Rope::materialize).as_deref(), Some("hi"));
        assert_eq!(s.type_of(), "string");

        let a = Cell::Array(alloc::vec![NanBox::number(1.0), NanBox::number(2.0)].into());
        assert_eq!(a.as_array().map(<[_]>::len), Some(2));
        assert_eq!(a.type_of(), "object");
    }

    /// A closure's captures: inline up to the cap, else in the `Vec`; the
    /// slice view, the `Vec` conversion and in-place writes agree either way.
    #[test]
    fn captures_inline_and_on_heap_agree() {
        let n = |x: f64| NanBox::number(x);
        for len in 0..=CAPTURES_INLINE_CAP + 2 {
            let vals: Vec<NanBox> = (0..len).map(|i| n(i as f64)).collect();
            let c = Captures::from_slice(&vals);
            assert_eq!(c.inline_len == ARRAY_ON_HEAP, len > CAPTURES_INLINE_CAP);
            assert_eq!(&*c, &vals[..]);
            assert_eq!(Captures::from(vals.clone()), c);
            assert!(
                c.inline[len.min(CAPTURES_INLINE_CAP)..]
                    .iter()
                    .all(|v| v.is_undefined())
            );
            let mut d = c.clone();
            if len > 0 {
                d[len - 1] = n(-1.0);
                assert_eq!(d[len - 1], n(-1.0));
                assert_eq!(d.len(), len);
            }
        }
    }

    /// Small arrays keep their elements inline until their count changes;
    /// every view (slice, `Vec`, equality) is the same either way.
    #[test]
    fn array_elems_inline_and_spilled_agree() {
        let n = |x: f64| NanBox::number(x);
        for len in 0..=ARRAY_INLINE_CAP + 2 {
            let vals: Vec<NanBox> = (0..len).map(|i| n(i as f64)).collect();
            let a = ArrayElems::from_slice(&vals);
            assert_eq!(a.is_inline(), len <= ARRAY_INLINE_CAP);
            assert_eq!(&*a, &vals[..]);
            assert_eq!(ArrayElems::from(vals.clone()), a);
            assert_eq!(a.clone().into_vec(), vals);
            // In-place writes stay inline; a push spills, keeping the elements.
            let mut b = a.clone();
            if len > 0 {
                b[0] = n(-1.0);
                assert_eq!(b.is_inline(), a.is_inline());
                assert_eq!(b[0], n(-1.0));
            }
            b.vec_mut().push(n(9.0));
            assert!(!b.is_inline());
            assert_eq!(b.len(), len + 1);
            assert_eq!(b[len], n(9.0));
            // Spilled and inline arrays of the same elements are equal.
            let mut c = ArrayElems::from_slice(&vals);
            c.vec_mut();
            assert_eq!(c, a);
            c.mark_side_state();
            assert_ne!(c, a);
        }
        assert!(ArrayElems::default().is_inline());
        assert!(ArrayElems::default().is_empty());
    }

    #[test]
    fn byte_store_owned_and_external() {
        // Owned: read + mutate in place.
        let mut s = ByteStore::Owned(alloc::vec![1u8, 2, 3]);
        assert_eq!(s.len(), 3);
        assert_eq!(s.plain().unwrap(), &[1, 2, 3]);
        s.plain_mut().unwrap()[1] = 9;
        assert_eq!(s.plain().unwrap(), &[1, 9, 3]);

        // External: zero-copy view over a caller-owned region; writes go through.
        let mut region = alloc::boxed::Box::new([10u8, 20, 30]);
        let ptr = region.as_mut_ptr();
        // SAFETY: `region` outlives `ext`; no free hook (caller owns it).
        #[allow(unsafe_code)]
        let mut ext = unsafe { ByteStore::external(ptr, 3, None) };
        assert_eq!(ext.plain().unwrap(), &[10, 20, 30]);
        ext.plain_mut().unwrap()[0] = 99;
        assert_eq!(region[0], 99); // wrote through to the external region
    }

    #[test]
    fn external_free_hook_runs_once_on_drop() {
        use core::sync::atomic::{AtomicUsize, Ordering};
        static FREED: AtomicUsize = AtomicUsize::new(0);
        #[allow(unsafe_code)]
        unsafe fn record_free(_p: *mut u8, _l: usize) {
            FREED.fetch_add(1, Ordering::SeqCst);
        }
        let mut region = alloc::boxed::Box::new([0u8; 4]);
        let ptr = region.as_mut_ptr();
        // SAFETY: region kept alive past the store; the hook only records.
        #[allow(unsafe_code)]
        let store = unsafe { ByteStore::external(ptr, 4, Some(record_free)) };
        let cell = Cell::Bytes(store);
        assert_eq!(FREED.load(Ordering::SeqCst), 0);
        drop(cell); // sweeping the cell runs the free hook exactly once
        assert_eq!(FREED.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn gc_traces_arrays_and_objects_uniformly() {
        // root array -> object -> (handle to) a leaf; plus an unreachable string.
        let mut heap: Heap<Cell> = Heap::new();
        let root_shape = Shape::root();

        let leaf = heap.alloc(Cell::Object(Object::new(Rc::clone(&root_shape))));
        let mut mid = Object::new(Rc::clone(&root_shape));
        mid.set("leaf", NanBox::handle(leaf.to_raw()));
        let mid_h = heap.alloc(Cell::Object(mid));
        let arr = heap.alloc(Cell::Array(
            alloc::vec![NanBox::handle(mid_h.to_raw())].into(),
        ));
        let _garbage = heap.alloc(Cell::Str(Rope::from("unreferenced")));
        assert_eq!(heap.len(), 4);

        let stats = crate::gc::collect(&mut heap, &[arr]);
        assert_eq!(stats.marked, 3); // arr -> mid -> leaf
        assert_eq!(stats.swept, 1); // the string
        assert!(heap.is_live(arr) && heap.is_live(mid_h) && heap.is_live(leaf));
    }

    #[test]
    fn every_cell_variant_shares_the_object_tag_byte() {
        // The tag is the niche in an object's first byte (see `Cell`): each
        // variant reads back a distinct first byte, and an object's is its
        // shaped-mode byte.
        let probe = |c: &Cell| {
            // SAFETY: reading the first byte of a live `Cell`, which is its
            // tag (see `Cell`) and always initialized.
            #[allow(unsafe_code)]
            unsafe {
                *core::ptr::addr_of!(*c).cast::<u8>()
            }
        };
        let cells = [
            Cell::Object(Object::new(Shape::root())),
            Cell::Str(Rope::from("s")),
            Cell::Array(alloc::vec![NanBox::undefined()].into()),
            Cell::Box(NanBox::number(1.0)),
            Cell::Native(7),
            Cell::HostFn(7),
            Cell::Date(0.0),
        ];
        let tags: Vec<u8> = cells.iter().map(probe).collect();
        assert_eq!(tags[0], 0);
        for (i, a) in tags.iter().enumerate() {
            for b in &tags[i + 1..] {
                assert_ne!(a, b, "cell tags collide: {tags:?}");
            }
        }
    }
}
