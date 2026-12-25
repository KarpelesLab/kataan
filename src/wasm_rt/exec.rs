//! The store (every runtime entity, shared by all instances in it) and the
//! interpreter over lowered code.
//!
//! Values live in one untyped `u64` slot stack; a call frame is a base pointer
//! into it (parameters, then locals, then operands). Wasm→wasm calls push a
//! [`Frame`] instead of recursing, so deep wasm recursion is bounded by the
//! configured call depth, never by the native stack.

use super::num;
use super::simd;
use super::{
    ConstExpr, ConstOp, DataMode, ElemMode, ExternKind, FuncType, GlobalType, ImportDesc,
    ImportHost, MemType, Module, NULL_REF, Op, PAGE_SIZE, TableType, Val, ValType, WasmRtError,
};
use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::ops::Deref;

/// The largest GC array, in slots.
const MAX_ARRAY_SLOTS: usize = 1 << 27;

/// The total operand-stack budget, in slots, across all frames of one call.
const MAX_STACK_SLOTS: usize = 1 << 22;

/// A function instance.
#[derive(Debug, Clone)]
pub(crate) enum FuncInst {
    /// A wasm function: the defining instance and its defined-function index.
    Wasm {
        inst: u32,
        code: u32,
        ty: FuncType,
        type_id: u32,
    },
    /// A host function, dispatched through the [`ImportHost`] by `id`.
    Host { id: u32, ty: FuncType, type_id: u32 },
}

impl FuncInst {
    fn ty(&self) -> &FuncType {
        match self {
            FuncInst::Wasm { ty, .. } | FuncInst::Host { ty, .. } => ty,
        }
    }

    /// The function's canonical type id.
    pub(crate) fn type_id(&self) -> u32 {
        match self {
            FuncInst::Wasm { type_id, .. } | FuncInst::Host { type_id, .. } => *type_id,
        }
    }
}

/// A table instance.
#[derive(Debug, Clone)]
pub(crate) struct TableInst {
    pub(crate) elems: Vec<u64>,
    pub(crate) ty: ValType,
    pub(crate) max: Option<u64>,
    /// A table64 (indexed by `i64`).
    pub(crate) addr64: bool,
}

/// A linear-memory instance.
#[derive(Debug, Clone)]
pub(crate) struct MemInst {
    /// The bytes of an unshared memory (empty for a shared one).
    pub(crate) data: Vec<u8>,
    pub(crate) max: Option<u64>,
    /// A memory64 (addressed by `i64`).
    pub(crate) addr64: bool,
    /// The host holds this memory's bytes (`data` is empty meanwhile): code
    /// of an instance using it must first ask the host for them with a
    /// [`HOST_MEMORY_FAULT`] call (see [`Store::set_memory_external`]).
    pub(crate) external: bool,
    /// A shared memory's bytes: a Shared Data Block other agents (and JS
    /// `SharedArrayBuffer`s) may hold too. Never external, never moved out.
    pub(crate) shared: Option<SharedMem>,
}

/// The data block of a shared memory (threads proposal) — the same
/// [`SharedBlock`](crate::cell::SharedBlock) a JS `SharedArrayBuffer` uses.
/// Other threads may access it while this one runs, so it is never lent as
/// a slice: every access copies through the block's race-safe accessors,
/// and the atomic instructions are its sequentially consistent RMWs.
#[derive(Clone)]
pub(crate) struct SharedMem(pub(crate) Arc<crate::cell::SharedBlock>);

impl core::fmt::Debug for SharedMem {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "SharedMem({} bytes)", self.0.len())
    }
}

impl MemInst {
    /// The bytes of an unshared memory (`None` for a shared one, which
    /// other threads may be writing).
    #[inline]
    pub(crate) fn plain(&self) -> Option<&[u8]> {
        self.shared.is_none().then_some(&self.data[..])
    }

    /// The memory's size in bytes.
    #[inline]
    pub(crate) fn len(&self) -> usize {
        match &self.shared {
            None => self.data.len(),
            Some(b) => b.0.len(),
        }
    }

    /// Copies `a..a + dst.len()` into `dst`; `false` out of bounds.
    #[inline]
    pub(crate) fn read(&self, a: usize, dst: &mut [u8]) -> bool {
        match &self.shared {
            None => match a.checked_add(dst.len()).and_then(|e| self.data.get(a..e)) {
                Some(src) => {
                    dst.copy_from_slice(src);
                    true
                }
                None => false,
            },
            Some(b) => b.0.read(a, dst),
        }
    }

    /// Writes `src` at `a`; `false` (nothing written) out of bounds.
    #[inline]
    pub(crate) fn write(&mut self, a: usize, src: &[u8]) -> bool {
        match &self.shared {
            None => match a
                .checked_add(src.len())
                .and_then(|e| self.data.get_mut(a..e))
            {
                Some(dst) => {
                    dst.copy_from_slice(src);
                    true
                }
                None => false,
            },
            Some(b) => b.0.write(a, src),
        }
    }

    /// Sets `n` bytes from `a` to `v`; `false` out of bounds.
    fn fill(&mut self, a: usize, n: usize, v: u8) -> bool {
        match &self.shared {
            None => match a.checked_add(n).and_then(|e| self.data.get_mut(a..e)) {
                Some(dst) => {
                    dst.fill(v);
                    true
                }
                None => false,
            },
            Some(b) => b.0.fill(a, n, v),
        }
    }
}

/// A global instance.
#[derive(Debug, Clone, Copy)]
pub(crate) struct GlobalInst {
    /// The value's bits (a `v128` uses all 128; other types the low 64).
    pub(crate) val: u128,
    pub(crate) ty: GlobalType,
}

/// A tag instance: its type (the payload of exceptions it tags).
#[derive(Debug, Clone)]
pub(crate) struct TagInst {
    pub(crate) ty: FuncType,
}

/// An exception instance: its tag (an address) and payload slots (a `v128`
/// takes two).
#[derive(Debug, Clone)]
pub(crate) struct ExnInst {
    pub(crate) tag: u32,
    pub(crate) payload: Vec<u64>,
}

/// A GC object (GC proposal): a struct's fields or an array's elements,
/// as interpreter slots (a `v128` takes two; packed fields hold their low
/// bits), and its canonical type.
#[derive(Debug, Clone, Default)]
pub(crate) struct GcObj {
    pub(crate) ty: u32,
    pub(crate) data: Vec<u64>,
}

/// The slot width of a field's storage.
fn storage_width(st: super::StorageType) -> usize {
    match st {
        super::StorageType::Val(ValType::V128) => 2,
        _ => 1,
    }
}

/// The bytes a packed/numeric array element takes in a data segment.
fn storage_bytes(st: super::StorageType) -> usize {
    match st {
        super::StorageType::I8 => 1,
        super::StorageType::I16 => 2,
        super::StorageType::Val(ValType::I64 | ValType::F64) => 8,
        super::StorageType::Val(ValType::V128) => 16,
        _ => 4,
    }
}

/// A value's slot as stored in a field of storage `st`.
fn pack_slot(st: super::StorageType, v: u64) -> u64 {
    match st {
        super::StorageType::I8 => v & 0xff,
        super::StorageType::I16 => v & 0xffff,
        super::StorageType::Val(_) => v,
    }
}

/// A field's stored slot read as its value (`signed` for `get_s`).
fn unpack_slot(st: super::StorageType, v: u64, signed: bool) -> u64 {
    match (st, signed) {
        (super::StorageType::I8, true) => u64::from(v as u8 as i8 as i32 as u32),
        (super::StorageType::I16, true) => u64::from(v as u16 as i16 as i32 as u32),
        _ => v,
    }
}

/// The default slots of a field of storage `st` (zero, or null).
fn default_slots(st: super::StorageType, out: &mut Vec<u64>) {
    match st {
        super::StorageType::Val(t) => Val::default_of(t).push_slots(out),
        _ => out.push(0),
    }
}

/// Whether slot `v` (of the cast type's hierarchy) is a value of reference
/// type `rt` (defined heap types by canonical id).
fn ref_matches(
    v: u64,
    rt: super::RefType,
    funcs: &[FuncInst],
    objs: &[GcObj],
    types: &super::types::TypeRegistry,
) -> bool {
    use super::HeapType as H;
    use super::anyref;
    if v == NULL_REF {
        return rt.nullable;
    }
    let obj = || {
        (v & anyref::TAG == anyref::OBJ)
            .then(|| objs.get((v as u32) as usize))
            .flatten()
    };
    let is_struct = |o: &GcObj| {
        matches!(
            types.defs.get(o.ty as usize).map(|d| &d.comp),
            Some(super::CompType::Struct(_))
        )
    };
    match rt.heap {
        H::Any | H::Func | H::Extern | H::Exn => true,
        H::None | H::NoFunc | H::NoExtern | H::NoExn => false,
        H::Eq => matches!(v & anyref::TAG, anyref::I31 | anyref::OBJ),
        H::I31 => v & anyref::TAG == anyref::I31,
        H::Struct => obj().is_some_and(is_struct),
        H::Array => obj().is_some_and(|o| !is_struct(o)),
        H::DefStruct(id) | H::DefArray(id) => obj().is_some_and(|o| types.sub(o.ty, id)),
        H::DefFunc(id) => funcs
            .get(v as usize)
            .is_some_and(|f| types.sub(f.type_id(), id)),
    }
}

/// A module's reference type in store terms (defined types by canonical id).
fn canon_rt(rt: super::RefType, ids: &[u32]) -> super::RefType {
    super::RefType {
        nullable: rt.nullable,
        heap: rt
            .heap
            .map_def(|i| ids.get(i as usize).copied().unwrap_or(u32::MAX)),
    }
}

/// The slot offset and storage of field `field` of canonical struct type `id`.
fn struct_field(
    types: &super::types::TypeRegistry,
    id: u32,
    field: u32,
) -> (usize, super::StorageType) {
    let mut off = 0;
    if let Some(super::CompType::Struct(fs)) = types.defs.get(id as usize).map(|d| &d.comp) {
        for (i, f) in fs.iter().enumerate() {
            if i == field as usize {
                return (off, f.storage);
            }
            off += storage_width(f.storage);
        }
    }
    (off, super::StorageType::Val(ValType::I32))
}

/// The element storage of canonical array type `id`.
fn array_storage(types: &super::types::TypeRegistry, id: u32) -> super::StorageType {
    match types.defs.get(id as usize).map(|d| &d.comp) {
        Some(super::CompType::Array(f)) => f.storage,
        _ => super::StorageType::Val(ValType::I32),
    }
}

/// Array elements of storage `st` read from a data segment's bytes
/// (little-endian).
fn read_elems(bytes: &[u8], st: super::StorageType) -> Vec<u64> {
    let z = storage_bytes(st);
    let mut out = Vec::with_capacity(bytes.len() / z * storage_width(st));
    for ch in bytes.chunks_exact(z) {
        let mut b = [0u8; 16];
        b[..z].copy_from_slice(ch);
        let v = u128::from_le_bytes(b);
        out.push(v as u64);
        if z == 16 {
            out.push((v >> 64) as u64);
        }
    }
    out
}

/// An element-segment instance (emptied by `elem.drop`).
#[derive(Debug, Clone)]
pub(crate) struct ElemInst {
    pub(crate) items: Vec<u64>,
    pub(crate) ty: ValType,
}

/// Why the interpreter loop returned to its driver.
enum Suspend {
    /// The activation returned.
    Done,
    /// A call to host function `addr` (`true`: a tail call).
    Host(u32, bool),
    /// The current instance's memory is held by the host.
    Fault,
    /// A shared-memory wait/notify (or a scheduling yield) for the host: a
    /// special host id ([`HOST_ATOMIC_WAIT`], …) and its arguments; an
    /// `i32` result (if the id has one) is pushed when the host returns.
    Atomic(usize, Vec<Val>),
}

/// The host-function id of a memory fault: the interpreter needs the bytes
/// of a memory the host marked external ([`Store::set_memory_external`]).
/// The one argument is the memory's address (as an `i32`); the host must put
/// the bytes back and clear the mark before returning (no results).
pub const HOST_MEMORY_FAULT: usize = usize::MAX;

/// The host-function id of a `memory.atomic.wait32/64` that must block: the
/// memory is shared and holds the expected value. Arguments: the memory's
/// address and the effective byte address (`i32`s), the timeout in
/// nanoseconds (`i64`, negative: none), the expected value (`i64`, the
/// operand masked to the access width) and the access width in bytes
/// (`i32`). The host suspends the calling agent until a notify for that
/// location (result `i32` 0, "ok") or the timeout (2, "timed-out"). The
/// value check and the enqueueing are one critical section: other threads
/// run meanwhile, so the host re-reads the location under its waiter-list
/// lock before enqueueing and answers 1, "not-equal", when it changed.
pub const HOST_ATOMIC_WAIT: usize = usize::MAX - 1;

/// The host-function id of a `memory.atomic.notify` on a shared memory:
/// arguments the memory's address, the effective byte address and the
/// maximum count (`i32`s; the count is unsigned); result the number of
/// waiters woken (`i32`).
pub const HOST_ATOMIC_NOTIFY: usize = usize::MAX - 2;

/// The host-function id of a scheduling point: every
/// [`ATOMIC_YIELD_INTERVAL`]th atomic access to a shared memory gives the
/// host a chance to let other agents run (a spin loop over an atomic load
/// must not starve the agent it waits for). No arguments, no results.
pub const HOST_ATOMIC_YIELD: usize = usize::MAX - 3;

/// Atomic accesses to shared memories between two [`HOST_ATOMIC_YIELD`]s.
pub const ATOMIC_YIELD_INTERVAL: u32 = 1024;

/// What a host without other agents answers for the special atomic host ids
/// ([`HOST_ATOMIC_WAIT`], [`HOST_ATOMIC_NOTIFY`], [`HOST_ATOMIC_YIELD`]):
/// nobody can notify a waiter, so a wait times out at once (an unbounded
/// one too — the answer an infinitely patient host would reach, as the
/// `$262.agent` deadlock breaker does), and a notify wakes nobody. `None`
/// for any other id.
#[must_use]
pub fn lone_agent_atomic(id: usize) -> Option<Vec<Val>> {
    match id {
        HOST_ATOMIC_WAIT => Some(alloc::vec![Val::I32(2)]),
        HOST_ATOMIC_NOTIFY => Some(alloc::vec![Val::I32(0)]),
        HOST_ATOMIC_YIELD => Some(Vec::new()),
        _ => None,
    }
}

/// The byte width of the atomic memory access with `0xfe` sub-opcode `sub`.
#[inline]
pub(crate) fn atomic_size(sub: u8) -> usize {
    match sub {
        0 | 1 => 4,
        2 => 8,
        _ => [4, 8, 1, 2, 1, 2, 4][usize::from(sub.wrapping_sub(0x10) % 7)],
    }
}

/// The error a host function returns to **suspend** the activation that
/// called it (JS Promise Integration): an activation started with
/// [`Store::invoke_suspendable`] then returns [`Run::Suspended`], to be
/// continued later with [`Store::resume`] and the host call's outcome. Any
/// other activation cannot suspend: there it is a trap.
pub const SUSPEND: &str = "suspend";

/// The error message of an execution that ended with an uncaught wasm
/// exception; the exception itself is the store's
/// [`take_exception`](Store::take_exception). A host function raises one
/// by returning [`Store::raise`]'s error.
pub const EXCEPTION: &str = "uncaught exception";

/// The host `externref` token a slot of type `t` holds, if any: a non-null
/// `externref` that is not an externalized internal reference, or an
/// internalized host reference in the `anyref` hierarchy.
pub(crate) fn extern_token(slot: u64, t: ValType) -> Option<u64> {
    use super::anyref;
    if slot == NULL_REF {
        return None;
    }
    let ValType::Ref(rt) = t else { return None };
    match rt.heap.family() {
        super::Family::Extern => {
            let tag = slot & anyref::TAG;
            (tag != anyref::I31 && tag != anyref::OBJ).then_some(slot)
        }
        super::Family::Any => (slot & anyref::TAG == anyref::HOST).then_some(slot & !anyref::TAG),
        _ => None,
    }
}

/// The module of live instance `inst`.
#[inline]
fn instance_module<M: Deref<Target = Module>>(
    modules: &[Option<M>],
    inst: usize,
) -> Result<&Module, WasmRtError> {
    modules[inst]
        .as_deref()
        .ok_or(WasmRtError("no such instance"))
}

/// The position of the running activation (for [`unwind`]).
struct Pos {
    inst: usize,
    code: usize,
    pc: usize,
    fp: usize,
}

/// Finds the handler of exception `exn` raised at `pos` (the op before
/// `pos.pc`): the innermost exception region of the function covering it,
/// then each region it hands over to, then the caller's (popping frames).
/// On a match the handler's values are pushed and `pos` moves to it
/// (`true`); `false` when the exception leaves the activation.
fn unwind<M: Deref<Target = Module>>(
    modules: &[Option<M>],
    instances: &[InstData],
    exns: &[ExnInst],
    frames: &mut Vec<Frame>,
    pos: &mut Pos,
    stack: &mut Vec<u64>,
    exn: u32,
) -> Result<bool, WasmRtError> {
    let e = exns
        .get(exn as usize)
        .ok_or(WasmRtError("unknown exception"))?;
    loop {
        let code = &instance_module(modules, pos.inst)?.code[pos.code];
        let loc = pos.pc.saturating_sub(1) as u32;
        let mut r = code
            .regions
            .iter()
            .rposition(|g| g.start <= loc && loc < g.end);
        while let Some(ri) = r {
            let g = &code.regions[ri];
            for h in &g.handlers {
                let hit = match h.tag {
                    None => true,
                    Some(x) => instances[pos.inst].tags[x as usize] == e.tag,
                };
                if !hit {
                    continue;
                }
                stack.truncate(pos.fp + h.target.height as usize);
                if h.legacy {
                    stack.push(u64::from(exn));
                }
                if h.tag.is_some() {
                    stack.extend_from_slice(&e.payload);
                }
                if h.push_ref {
                    stack.push(u64::from(exn));
                }
                pos.pc = h.target.pc as usize;
                return Ok(true);
            }
            r = g.next.map(|n| n as usize);
        }
        let Some(f) = frames.pop() else {
            return Ok(false);
        };
        pos.inst = f.inst as usize;
        pos.code = f.code as usize;
        pos.pc = f.pc as usize;
        pos.fp = f.fp as usize;
    }
}

/// Whether the host holds one of the memories of instance `d`.
#[inline]
fn host_holds(mems: &[MemInst], d: &InstData) -> bool {
    d.mems.iter().any(|a| mems[*a as usize].external)
}

/// A suspended caller frame of the interpreter.
struct Frame {
    inst: u32,
    code: u32,
    pc: u32,
    fp: u32,
}

/// How a suspendable activation ([`Store::invoke_suspendable`],
/// [`Store::resume`]) ended this time.
pub enum Run {
    /// It returned these results.
    Done(Vec<Val>),
    /// A host function suspended it ([`SUSPEND`]).
    Suspended(Box<Suspended>),
}

/// A suspended activation (JS Promise Integration): every wasm frame from
/// the entry function down to the host call that suspended it, as indices
/// and stack slots — nothing borrowed, so it waits outside the store while
/// other code runs, and [`Store::resume`] continues it with the host call's
/// outcome.
pub struct Suspended {
    st: ExecState,
    stack: Vec<u64>,
    /// The entry function's result types.
    results: Vec<ValType>,
    /// The suspended host call's result types.
    host_results: Vec<ValType>,
    /// Whether that host call was a tail call.
    tail: bool,
}

impl Suspended {
    /// The result types the suspended host call owes.
    #[must_use]
    pub fn host_results(&self) -> &[ValType] {
        &self.host_results
    }
}

/// One activation of the interpreter (an `invoke`): the frame stack plus the
/// current frame's position, kept as indices so it survives a host call that
/// changes the store.
struct ExecState {
    frames: Vec<Frame>,
    inst: u32,
    code: u32,
    pc: u32,
    fp: u32,
    fuel: u64,
    /// An exception a host function threw at the current position, to be
    /// raised there when the loop resumes.
    throwing: Option<u32>,
    /// Atomic accesses to shared memories since the last
    /// [`HOST_ATOMIC_YIELD`].
    atomics: u32,
    /// The host call a [`SUSPEND`] interrupted: its result types and
    /// whether it was a tail call.
    pending: Option<(Vec<ValType>, bool)>,
}

/// The address maps of one module instance.
#[derive(Debug, Clone, Default)]
pub(crate) struct InstData {
    pub(crate) funcs: Vec<u32>,
    pub(crate) tables: Vec<u32>,
    pub(crate) mems: Vec<u32>,
    pub(crate) globals: Vec<u32>,
    pub(crate) elems: Vec<u32>,
    pub(crate) datas: Vec<u32>,
    pub(crate) tags: Vec<u32>,
    /// The canonical type id of each of the module's types.
    pub(crate) type_ids: Vec<u32>,
}

/// Access to the store's linear memories from inside a host function call
/// (the store itself is busy executing). A host that mirrors a memory into
/// another owner — e.g. a JS `ArrayBuffer` — can move the bytes out before
/// running foreign code and back in afterwards.
pub struct HostMemories<'a>(&'a mut Vec<MemInst>);

impl HostMemories<'_> {
    /// The bytes of memory `addr`.
    pub fn memory_mut(&mut self, addr: u32) -> Option<&mut Vec<u8>> {
        self.0
            .get_mut(addr as usize)
            .filter(|m| m.shared.is_none())
            .map(|m| &mut m.data)
    }
}

/// A host-call dispatcher that may also access the store's memories.
pub type MemHost<'a> =
    &'a mut dyn FnMut(usize, &[Val], &mut HostMemories) -> Result<Vec<Val>, WasmRtError>;

/// A re-entrant host-call dispatcher: it receives the whole store, so a host
/// function may inspect or change any entity, instantiate further modules, or
/// call back into wasm (including the instance that called it) with
/// [`Store::invoke_reentrant`]. The suspended caller keeps only indices, so it
/// resumes correctly over whatever the store looks like afterwards.
pub type StoreHost<'a, M> =
    &'a mut dyn FnMut(usize, &[Val], &mut Store<M>) -> Result<Vec<Val>, WasmRtError>;

/// An external value: the store address of a function, table, memory or global
/// (what an import is satisfied with, and what an export resolves to).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Extern {
    /// A function address.
    Func(u32),
    /// A table address.
    Table(u32),
    /// A memory address.
    Memory(u32),
    /// A global address.
    Global(u32),
    /// A tag address.
    Tag(u32),
}

/// Why instantiation failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstantiateError {
    /// The supplied imports don't match the module's import declarations.
    Link(WasmRtError),
    /// A trap during segment initialization or the start function.
    Trap(WasmRtError),
}

impl InstantiateError {
    /// The underlying error, whichever phase it came from.
    #[must_use]
    pub fn error(&self) -> &WasmRtError {
        match self {
            InstantiateError::Link(e) | InstantiateError::Trap(e) => e,
        }
    }
}

/// A WebAssembly store: every function, table, memory, global and segment
/// instance, plus the module instances that reference them. `M` is how the
/// store holds each instance's module (a borrow `&Module` or an owning
/// `Rc<Module>`).
pub struct Store<M: Deref<Target = Module>> {
    /// Each instance's module (`None` for a freed or half-built instance).
    pub(crate) modules: Vec<Option<M>>,
    pub(crate) instances: Vec<InstData>,
    pub(crate) funcs: Vec<FuncInst>,
    pub(crate) tables: Vec<TableInst>,
    pub(crate) mems: Vec<MemInst>,
    pub(crate) globals: Vec<GlobalInst>,
    pub(crate) elems: Vec<ElemInst>,
    pub(crate) datas: Vec<Vec<u8>>,
    pub(crate) tags: Vec<TagInst>,
    pub(crate) exns: Vec<ExnInst>,
    /// The exception an execution ended with (see [`EXCEPTION`]), until the
    /// host takes it ([`Store::take_exception`]).
    pub(crate) exception: Option<u32>,
    pub(crate) limits: crate::limits::WasmLimits,
    /// Which slots of each entity vector are free (see `gc`).
    pub(crate) slots: super::gc::StoreSlots,
    /// Linear-memory bytes allocated (new memories, growth) since the host
    /// last took the count ([`Store::take_memory_allocated`]).
    pub(crate) mem_allocated: usize,
    /// The canonical types of every instantiated module.
    pub(crate) types: super::types::TypeRegistry,
    /// GC objects (structs and arrays).
    pub(crate) gc_objs: Vec<GcObj>,
    /// The state of the activation a [`SUSPEND`] just stopped, on its way
    /// out to [`Store::invoke_suspendable`].
    suspended_state: Option<ExecState>,
}

fn trap<T>(m: &'static str) -> Result<T, WasmRtError> {
    Err(WasmRtError(m))
}

/// The most pages a memory of declared maximum `max` may have at run time:
/// the maximum, within 4 GiB (65,536 pages — a memory64 too) and the
/// configured cap.
fn mem_cap(max: Option<u64>, limits: &crate::limits::WasmLimits) -> u64 {
    let hard = u64::from(super::decode::MAX_PAGES).min(u64::from(limits.max_mem_pages));
    max.map_or(hard, |m| m.min(hard))
}

/// Grows `data` by `delta` pages within `max` (and the 4 GiB / configured
/// caps), returning the old page count or `None` on failure.
fn grow_memory(m: &mut MemInst, delta: u64, limits: &crate::limits::WasmLimits) -> Option<u64> {
    let old = (m.len() / PAGE_SIZE) as u64;
    let new = old.checked_add(delta)?;
    if new > mem_cap(m.max, limits) {
        return None;
    }
    let bytes = (new as usize).checked_mul(PAGE_SIZE)?;
    if let Some(b) = &m.shared {
        // A shared memory grows in place, inside the capacity it reserved
        // when made: every agent's view sees it.
        return b.0.grow(bytes).then_some(old);
    }
    let extra = bytes - m.data.len();
    if m.data.try_reserve_exact(extra).is_err() {
        return None;
    }
    m.data.resize(bytes, 0);
    Some(old)
}

fn grow_table(
    t: &mut TableInst,
    delta: u64,
    init: u64,
    limits: &crate::limits::WasmLimits,
) -> Option<u64> {
    let old = t.elems.len() as u64;
    let new = old.checked_add(delta)?;
    let cap = t
        .max
        .unwrap_or(u64::MAX)
        .min(u64::from(limits.max_table_elems))
        .min(u64::from(u32::MAX));
    if new > cap {
        return None;
    }
    if t.elems.try_reserve_exact(delta as usize).is_err() {
        return None;
    }
    t.elems.resize(new as usize, init);
    Some(old)
}

fn new_memory(ty: MemType, limits: &crate::limits::WasmLimits) -> Result<MemInst, WasmRtError> {
    if ty.min > mem_cap(None, limits) {
        return trap("memory size exceeds limit");
    }
    let bytes = (ty.min as usize)
        .checked_mul(PAGE_SIZE)
        .ok_or(WasmRtError("memory size overflow"))?;
    let mut data = Vec::new();
    let shared = if ty.shared {
        // A shared memory never moves (other threads hold it), so it
        // reserves its maximum now; when that much address space is not to
        // be had, a smaller reservation still works — `memory.grow` past it
        // then fails, as the spec allows any grow to.
        let cap = mem_cap(ty.max, limits).max(ty.min);
        let mut pages = cap;
        loop {
            if let Some(b) = crate::cell::SharedBlock::try_new(bytes, pages as usize * PAGE_SIZE) {
                break Some(SharedMem(Arc::new(b)));
            }
            if pages == ty.min {
                return trap("out of memory");
            }
            pages = ty.min + (pages - ty.min) / 2;
        }
    } else {
        data.try_reserve_exact(bytes)
            .map_err(|_| WasmRtError("out of memory"))?;
        data.resize(bytes, 0);
        None
    };
    Ok(MemInst {
        data,
        max: ty.max,
        addr64: ty.addr64,
        external: false,
        shared,
    })
}

impl<M: Deref<Target = Module>> Store<M> {
    /// An empty store whose executions use `limits` (call depth, fuel, caps).
    #[must_use]
    pub fn new(limits: crate::limits::WasmLimits) -> Self {
        Store {
            modules: Vec::new(),
            instances: Vec::new(),
            funcs: Vec::new(),
            tables: Vec::new(),
            mems: Vec::new(),
            globals: Vec::new(),
            elems: Vec::new(),
            datas: Vec::new(),
            tags: Vec::new(),
            exns: Vec::new(),
            exception: None,
            limits,
            slots: super::gc::StoreSlots::default(),
            mem_allocated: 0,
            types: super::types::TypeRegistry::default(),
            gc_objs: Vec::new(),
            suspended_state: None,
        }
    }

    /// Whether value `v` belongs to (store-level) type `t`: its kind fits,
    /// and a function reference's type is a subtype of a concrete `t`.
    pub(crate) fn val_fits(&self, v: Val, t: ValType) -> bool {
        if !v.fits(t) {
            return false;
        }
        match (v, t) {
            (Val::FuncRef(Some(a)), ValType::Ref(rt)) => match rt.heap {
                super::HeapType::DefFunc(id) => self
                    .funcs
                    .get(a as usize)
                    .is_some_and(|f| self.types.sub(f.type_id(), id)),
                super::HeapType::NoFunc => false,
                _ => true,
            },
            (Val::ExternRef(Some(_)), ValType::Ref(rt)) => rt.heap != super::HeapType::NoExtern,
            (Val::AnyRef(Some(b)), ValType::Ref(rt)) => {
                ref_matches(b, rt, &self.funcs, &self.gc_objs, &self.types)
            }
            (Val::ExnRef(Some(_)), ValType::Ref(rt)) => rt.heap != super::HeapType::NoExn,
            _ => true,
        }
    }

    /// Whether value `v` belongs to (store-level, canonical) type `t`.
    #[must_use]
    pub fn val_fits_pub(&self, v: Val, t: ValType) -> bool {
        self.val_fits(v, t)
    }

    /// Module `m`'s value type `t` in this store's terms (defined types by
    /// canonical id).
    fn canon_vt(ids: &[u32], t: ValType) -> ValType {
        t.map_def(|i| ids.get(i as usize).copied().unwrap_or(u32::MAX))
    }

    fn canon_ft(ids: &[u32], ft: &FuncType) -> FuncType {
        FuncType {
            params: ft.params.iter().map(|t| Self::canon_vt(ids, *t)).collect(),
            results: ft.results.iter().map(|t| Self::canon_vt(ids, *t)).collect(),
        }
    }

    /// Replaces the execution limits (call depth, fuel, growth caps) used by
    /// later calls.
    pub fn set_limits(&mut self, limits: crate::limits::WasmLimits) {
        self.limits = limits;
    }

    /// The host id of function `addr`, or `None` for a wasm function.
    #[must_use]
    pub fn host_func_id(&self, addr: u32) -> Option<u32> {
        match self.funcs.get(addr as usize)? {
            FuncInst::Host { id, .. } => Some(*id),
            FuncInst::Wasm { .. } => None,
        }
    }

    /// The index of wasm function `addr` in its defining module's function
    /// index space (imports first) — the JS API's name of an Exported
    /// Function — or `None` for a host function.
    #[must_use]
    pub fn func_index(&self, addr: u32) -> Option<u32> {
        match self.funcs.get(addr as usize)? {
            FuncInst::Wasm { inst, code, .. } => {
                let m = self.modules.get(*inst as usize)?.as_deref()?;
                Some(m.n_func_imports as u32 + code)
            }
            FuncInst::Host { .. } => None,
        }
    }

    /// Calls `f` with every non-null `externref` value held by the store (in
    /// tables, globals, element segments, exception payloads and GC struct
    /// and array fields) — what a host that maps
    /// `externref` tokens to its own objects must keep alive while the store
    /// is idle.
    pub fn for_each_externref(&self, f: &mut dyn FnMut(u64)) {
        for t in &self.tables {
            for s in &t.elems {
                if let Some(tok) = extern_token(*s, t.ty) {
                    f(tok);
                }
            }
        }
        for g in &self.globals {
            if let Some(tok) = extern_token(g.val as u64, g.ty.ty) {
                f(tok);
            }
        }
        for e in &self.elems {
            for s in &e.items {
                if let Some(tok) = extern_token(*s, e.ty) {
                    f(tok);
                }
            }
        }
        // Exception payloads (a freed exception's payload is empty).
        for e in &self.exns {
            let Some(t) = self.tags.get(e.tag as usize) else {
                continue;
            };
            let mut at = 0;
            for ty in &t.ty.params {
                if let Some(tok) = e.payload.get(at).and_then(|s| extern_token(*s, *ty)) {
                    f(tok);
                }
                at += ty.width();
            }
        }
        // GC struct and array fields (a freed object's data is empty).
        for o in &self.gc_objs {
            match self.types.defs.get(o.ty as usize).map(|d| &d.comp) {
                Some(super::CompType::Struct(fs)) => {
                    let mut at = 0;
                    for fd in fs {
                        if let super::StorageType::Val(t) = fd.storage {
                            if let Some(tok) = o.data.get(at).and_then(|s| extern_token(*s, t)) {
                                f(tok);
                            }
                            at += t.width();
                        } else {
                            at += 1;
                        }
                    }
                }
                Some(super::CompType::Array(fd)) => {
                    if let super::StorageType::Val(t) = fd.storage
                        && t.is_ref()
                    {
                        for s in &o.data {
                            if let Some(tok) = extern_token(*s, t) {
                                f(tok);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// Allocates a host function of type `ty`; calls to it are dispatched to
    /// the [`ImportHost`] with `id`. Returns its address.
    pub fn alloc_host_func(&mut self, ty: FuncType, id: u32) -> u32 {
        let type_id = self.types.intern_func(&ty);
        super::gc::place(
            &mut self.funcs,
            &mut self.slots.funcs,
            FuncInst::Host { id, ty, type_id },
        )
    }

    /// Allocates a host function of `m`'s function type `type_index` (its
    /// canonical type, so it may satisfy a typed import of `m`).
    pub fn alloc_host_func_for(&mut self, m: &Module, type_index: u32, id: u32) -> u32 {
        let ids = self.types.intern_module(m);
        let ty = m
            .types
            .get(type_index as usize)
            .map(|ft| Self::canon_ft(&ids, ft))
            .unwrap_or_default();
        let type_id = ids.get(type_index as usize).copied().unwrap_or(u32::MAX);
        super::gc::place(
            &mut self.funcs,
            &mut self.slots.funcs,
            FuncInst::Host { id, ty, type_id },
        )
    }

    /// Allocates a table of `ty` with every slot set to `init`.
    ///
    /// # Errors
    /// If `init` doesn't match the element type or the size exceeds the caps.
    pub fn alloc_table(&mut self, ty: &TableType, init: Val) -> Result<u32, WasmRtError> {
        if !self.val_fits(init, ty.elem) {
            return trap("type mismatch");
        }
        if ty.min > u64::from(self.limits.max_table_elems) || ty.min > u64::from(u32::MAX) {
            return trap("table size exceeds limit");
        }
        let t = TableInst {
            elems: vec![init.to_slot(); ty.min as usize],
            ty: ty.elem,
            max: ty.max,
            addr64: ty.addr64,
        };
        Ok(super::gc::place(
            &mut self.tables,
            &mut self.slots.tables,
            t,
        ))
    }

    /// Allocates a zero-filled memory of `ty`.
    ///
    /// # Errors
    /// If the size exceeds the caps or cannot be allocated.
    pub fn alloc_memory(&mut self, ty: MemType) -> Result<u32, WasmRtError> {
        let m = new_memory(ty, &self.limits)?;
        self.mem_allocated += m.len();
        Ok(super::gc::place(&mut self.mems, &mut self.slots.mems, m))
    }

    /// Allocates a memory holding exactly `bytes` (whose length should be a
    /// multiple of the page size), with an optional page maximum (`addr64`:
    /// a memory64).
    pub fn alloc_memory_from(&mut self, bytes: Vec<u8>, max: Option<u64>, addr64: bool) -> u32 {
        let m = MemInst {
            data: bytes,
            max,
            addr64,
            external: false,
            shared: None,
        };
        super::gc::place(&mut self.mems, &mut self.slots.mems, m)
    }

    /// Allocates a shared memory over an existing Shared Data Block (whose
    /// length should be a multiple of the page size) — how a host adopts a
    /// shared memory another agent created.
    pub fn alloc_shared_memory(
        &mut self,
        block: Arc<crate::cell::SharedBlock>,
        max: Option<u64>,
        addr64: bool,
    ) -> u32 {
        let m = MemInst {
            data: Vec::new(),
            max,
            addr64,
            external: false,
            shared: Some(SharedMem(block)),
        };
        super::gc::place(&mut self.mems, &mut self.slots.mems, m)
    }

    /// The Shared Data Block of memory `addr`, if it is a shared memory.
    #[must_use]
    pub fn memory_shared_block(&self, addr: u32) -> Option<Arc<crate::cell::SharedBlock>> {
        self.mems
            .get(addr as usize)
            .and_then(|m| m.shared.as_ref())
            .map(|b| b.0.clone())
    }

    /// Allocates a global of `ty` holding `val`.
    ///
    /// # Errors
    /// If `val`'s type doesn't match.
    pub fn alloc_global(&mut self, ty: GlobalType, val: Val) -> Result<u32, WasmRtError> {
        if !self.val_fits(val, ty.ty) {
            return trap("type mismatch");
        }
        let g = GlobalInst {
            val: val.to_wide(),
            ty,
        };
        Ok(super::gc::place(
            &mut self.globals,
            &mut self.slots.globals,
            g,
        ))
    }

    /// Allocates a tag whose exceptions carry `ty.params` (`ty.results`
    /// must be empty).
    ///
    /// # Errors
    /// If `ty` has results.
    pub fn alloc_tag(&mut self, ty: FuncType) -> Result<u32, WasmRtError> {
        if !ty.results.is_empty() {
            return trap("non-empty tag result type");
        }
        Ok(super::gc::place(
            &mut self.tags,
            &mut self.slots.tags,
            TagInst { ty },
        ))
    }

    /// The type of tag `addr`.
    #[must_use]
    pub fn tag_type(&self, addr: u32) -> Option<&FuncType> {
        self.tags.get(addr as usize).map(|t| &t.ty)
    }

    /// Allocates an exception of tag `tag` carrying `args`.
    ///
    /// # Errors
    /// If the tag is unknown or `args` don't match its parameters.
    pub fn alloc_exception(&mut self, tag: u32, args: &[Val]) -> Result<u32, WasmRtError> {
        let ty = &self
            .tags
            .get(tag as usize)
            .ok_or(WasmRtError("unknown tag"))?
            .ty;
        if args.len() != ty.params.len() || args.iter().zip(&ty.params).any(|(a, t)| !a.fits(*t)) {
            return trap("type mismatch");
        }
        let mut payload = Vec::new();
        for a in args {
            a.push_slots(&mut payload);
        }
        Ok(super::gc::place(
            &mut self.exns,
            &mut self.slots.exns,
            ExnInst { tag, payload },
        ))
    }

    /// The tag of exception `exn`.
    #[must_use]
    pub fn exception_tag(&self, exn: u32) -> Option<u32> {
        self.exns.get(exn as usize).map(|e| e.tag)
    }

    /// The payload of exception `exn`, typed by its tag.
    #[must_use]
    pub fn exception_args(&self, exn: u32) -> Option<Vec<Val>> {
        let e = self.exns.get(exn as usize)?;
        let ty = &self.tags.get(e.tag as usize)?.ty;
        Some(vals_from_slots(&ty.params, &e.payload))
    }

    /// Takes the exception the last execution ended with (its error was
    /// [`EXCEPTION`]).
    pub fn take_exception(&mut self) -> Option<u32> {
        self.exception.take()
    }

    /// Makes a host function throw exception `exn` into wasm: return the
    /// error this gives from the host dispatcher.
    pub fn raise(&mut self, exn: u32) -> WasmRtError {
        self.exception = Some(exn);
        WasmRtError(EXCEPTION)
    }

    /// The type of function `addr`.
    #[must_use]
    pub fn func_type(&self, addr: u32) -> Option<&FuncType> {
        self.funcs.get(addr as usize).map(FuncInst::ty)
    }

    /// Whether the GC object at `addr` is a struct (`Some(true)`) or an
    /// array (`Some(false)`).
    #[must_use]
    pub fn gc_is_struct(&self, addr: u32) -> Option<bool> {
        let o = self.gc_objs.get(addr as usize)?;
        Some(matches!(
            self.types.defs.get(o.ty as usize).map(|d| &d.comp),
            Some(super::CompType::Struct(_))
        ))
    }

    /// The slots of GC array `addr` (a packed element's in its low bits).
    #[must_use]
    pub fn gc_array_slots(&self, addr: u32) -> Option<Vec<u64>> {
        let o = self.gc_objs.get(addr as usize)?;
        matches!(
            self.types.defs.get(o.ty as usize).map(|d| &d.comp),
            Some(super::CompType::Array(_))
        )
        .then(|| o.data.clone())
    }

    /// Overwrites slots of GC array `addr` from `at` (in bounds only).
    pub fn gc_array_write(&mut self, addr: u32, at: usize, vals: &[u64]) {
        if let Some(o) = self.gc_objs.get_mut(addr as usize)
            && let Some(dst) = o.data.get_mut(at..at + vals.len())
        {
            dst.copy_from_slice(vals);
        }
    }

    /// Whether function `addr`'s type is a subtype of canonical type `id`.
    #[must_use]
    pub fn func_has_type(&self, addr: u32, id: u32) -> bool {
        self.funcs
            .get(addr as usize)
            .is_some_and(|f| self.types.sub(f.type_id(), id))
    }

    /// The type and current value of global `addr`.
    #[must_use]
    pub fn global(&self, addr: u32) -> Option<(GlobalType, Val)> {
        self.globals
            .get(addr as usize)
            .map(|g| (g.ty, Val::from_wide(g.val, g.ty.ty)))
    }

    /// Overwrites global `addr` (regardless of mutability — host access).
    ///
    /// # Errors
    /// If the address or the value's type is wrong.
    pub fn set_global(&mut self, addr: u32, v: Val) -> Result<(), WasmRtError> {
        let g = self
            .globals
            .get_mut(addr as usize)
            .ok_or(WasmRtError("unknown global"))?;
        let ty = g.ty.ty;
        if !self.val_fits(v, ty) {
            return trap("type mismatch");
        }
        let g = &mut self.globals[addr as usize];
        g.val = v.to_wide();
        Ok(())
    }

    /// The bytes of memory `addr`.
    #[must_use]
    pub fn memory(&self, addr: u32) -> Option<&[u8]> {
        self.mems.get(addr as usize).and_then(MemInst::plain)
    }

    /// The size in bytes of memory `addr` (shared or not).
    #[must_use]
    pub fn memory_len(&self, addr: u32) -> Option<usize> {
        self.mems.get(addr as usize).map(MemInst::len)
    }

    /// The owned bytes of unshared memory `addr`, mutable (`None` for a
    /// shared memory: see [`memory_bytes_mut`](Self::memory_bytes_mut)).
    pub fn memory_mut(&mut self, addr: u32) -> Option<&mut Vec<u8>> {
        self.mems
            .get_mut(addr as usize)
            .filter(|m| m.shared.is_none())
            .map(|m| &mut m.data)
    }

    /// The bytes of unshared memory `addr`, mutable (`None` for a shared
    /// memory, whose bytes other threads may be accessing).
    pub fn memory_bytes_mut(&mut self, addr: u32) -> Option<&mut [u8]> {
        self.mems
            .get_mut(addr as usize)
            .filter(|m| m.shared.is_none())
            .map(|m| &mut m.data[..])
    }

    /// Takes the count of linear-memory bytes allocated (new memories and
    /// growth) since the last call — for a host that schedules its garbage
    /// collector by memory pressure.
    pub fn take_memory_allocated(&mut self) -> usize {
        core::mem::take(&mut self.mem_allocated)
    }

    /// The declared page maximum of memory `addr`.
    #[must_use]
    pub fn memory_max(&self, addr: u32) -> Option<u64> {
        self.mems.get(addr as usize).and_then(|m| m.max)
    }

    /// Whether memory `addr` is a memory64 (addressed by `i64`).
    #[must_use]
    pub fn memory_addr64(&self, addr: u32) -> bool {
        self.mems.get(addr as usize).is_some_and(|m| m.addr64)
    }

    /// Grows memory `addr` by `delta` pages; the old size in pages, or `None`.
    pub fn grow_memory(&mut self, addr: u32, delta: u64) -> Option<u64> {
        let limits = self.limits;
        let old = grow_memory(self.mems.get_mut(addr as usize)?, delta, &limits)?;
        self.mem_allocated += delta as usize * PAGE_SIZE;
        Some(old)
    }

    /// Table `addr`'s type: element type, current size (as its minimum),
    /// maximum and address type.
    #[must_use]
    pub fn table_info(&self, addr: u32) -> Option<TableType> {
        self.tables.get(addr as usize).map(|t| TableType {
            elem: t.ty,
            min: t.elems.len() as u64,
            max: t.max,
            addr64: t.addr64,
        })
    }

    /// Element `i` of table `addr`.
    #[must_use]
    pub fn table_get(&self, addr: u32, i: u64) -> Option<Val> {
        let t = self.tables.get(addr as usize)?;
        let i = usize::try_from(i).ok()?;
        t.elems.get(i).map(|s| Val::from_slot(*s, t.ty))
    }

    /// Sets element `i` of table `addr`.
    ///
    /// # Errors
    /// Out-of-range address/index, or a value of the wrong type.
    pub fn table_set(&mut self, addr: u32, i: u64, v: Val) -> Result<(), WasmRtError> {
        let ty = self
            .tables
            .get(addr as usize)
            .ok_or(WasmRtError("unknown table"))?
            .ty;
        if !self.val_fits(v, ty) {
            return trap("type mismatch");
        }
        let t = &mut self.tables[addr as usize];
        *usize::try_from(i)
            .ok()
            .and_then(|i| t.elems.get_mut(i))
            .ok_or(WasmRtError("out of bounds table access"))? = v.to_slot();
        Ok(())
    }

    /// Grows table `addr` by `delta` slots set to `init`; the old size, or
    /// `None` if the growth is refused.
    pub fn grow_table(&mut self, addr: u32, delta: u64, init: Val) -> Option<u64> {
        let limits = self.limits;
        let ty = self.tables.get(addr as usize)?.ty;
        if !self.val_fits(init, ty) {
            return None;
        }
        let t = self.tables.get_mut(addr as usize)?;
        grow_table(t, delta, init.to_slot(), &limits)
    }

    /// The module of instance `inst`.
    #[must_use]
    pub fn instance_module(&self, inst: u32) -> Option<&Module> {
        self.modules.get(inst as usize)?.as_deref()
    }

    /// Resolves export `name` of instance `inst`.
    #[must_use]
    pub fn export(&self, inst: u32, name: &str) -> Option<Extern> {
        let m = self.modules.get(inst as usize)?.as_deref()?;
        let d = &self.instances[inst as usize];
        let e = m.exports.iter().find(|e| e.name == name)?;
        let i = e.index as usize;
        Some(match e.kind {
            ExternKind::Func => Extern::Func(d.funcs[i]),
            ExternKind::Table => Extern::Table(d.tables[i]),
            ExternKind::Memory => Extern::Memory(d.mems[i]),
            ExternKind::Global => Extern::Global(d.globals[i]),
            ExternKind::Tag => Extern::Tag(d.tags[i]),
        })
    }

    /// The store address of instance `inst`'s function `index`.
    #[must_use]
    pub fn instance_func(&self, inst: u32, index: u32) -> Option<u32> {
        self.instances
            .get(inst as usize)?
            .funcs
            .get(index as usize)
            .copied()
    }

    /// The store address of instance `inst`'s memory `index`.
    #[must_use]
    pub fn instance_memory(&self, inst: u32, index: u32) -> Option<u32> {
        self.instances
            .get(inst as usize)?
            .mems
            .get(index as usize)
            .copied()
    }

    /// The store address of instance `inst`'s table `index`.
    #[must_use]
    pub fn instance_table(&self, inst: u32, index: u32) -> Option<u32> {
        self.instances
            .get(inst as usize)?
            .tables
            .get(index as usize)
            .copied()
    }

    /// The store address of instance `inst`'s global `index`.
    #[must_use]
    pub fn instance_global(&self, inst: u32, index: u32) -> Option<u32> {
        self.instances
            .get(inst as usize)?
            .globals
            .get(index as usize)
            .copied()
    }

    /// Whether data segment `index` of instance `inst` has been dropped.
    #[must_use]
    pub(crate) fn data_dropped(&self, inst: u32, index: usize) -> bool {
        self.instances
            .get(inst as usize)
            .and_then(|d| d.datas.get(index))
            .is_none_or(|a| self.datas[*a as usize].is_empty())
    }

    /// Checks that `ext` satisfies import `desc` (the spec's extern subtyping).
    fn check_import(
        &self,
        m: &Module,
        ids: &[u32],
        desc: &ImportDesc,
        ext: Extern,
    ) -> Result<(), WasmRtError> {
        let bad = WasmRtError("incompatible import type");
        let limits_ok = |cur: u64, max: Option<u64>, want_min: u64, want_max: Option<u64>| {
            cur >= want_min
                && match want_max {
                    None => true,
                    Some(wm) => max.is_some_and(|x| x <= wm),
                }
        };
        match (desc, ext) {
            (ImportDesc::Func(t), Extern::Func(a)) => {
                let want = ids.get(*t as usize).copied().ok_or(bad.clone())?;
                let have = self.funcs.get(a as usize).ok_or(bad.clone())?.type_id();
                if !self.types.sub(have, want) {
                    return Err(bad);
                }
            }
            (ImportDesc::Table(tt), Extern::Table(a)) => {
                let t = self.tables.get(a as usize).ok_or(bad.clone())?;
                let want = Self::canon_vt(ids, tt.elem);
                if !(self.types.val_sub(t.ty, want) && self.types.val_sub(want, t.ty))
                    || t.addr64 != tt.addr64
                    || !limits_ok(t.elems.len() as u64, t.max, tt.min, tt.max)
                {
                    return Err(bad);
                }
            }
            (ImportDesc::Memory(mt), Extern::Memory(a)) => {
                let mm = self.mems.get(a as usize).ok_or(bad.clone())?;
                let pages = (mm.len() / PAGE_SIZE) as u64;
                if mm.shared.is_some() != mt.shared
                    || mm.addr64 != mt.addr64
                    || !limits_ok(pages, mm.max, mt.min, mt.max)
                {
                    return Err(bad);
                }
            }
            (ImportDesc::Global(gt), Extern::Global(a)) => {
                let g = self.globals.get(a as usize).ok_or(bad.clone())?;
                let want = Self::canon_vt(ids, gt.ty);
                let ok = g.ty.mutable == gt.mutable
                    && self.types.val_sub(g.ty.ty, want)
                    && (!gt.mutable || self.types.val_sub(want, g.ty.ty));
                if !ok {
                    return Err(bad);
                }
            }
            (ImportDesc::Tag(t), Extern::Tag(a)) => {
                let have = self.tags.get(a as usize).ok_or(bad.clone())?;
                if Self::canon_ft(ids, &m.types[*t as usize]) != have.ty {
                    return Err(bad);
                }
            }
            _ => return Err(bad),
        }
        Ok(())
    }

    fn eval_const(&mut self, d: &InstData, e: &ConstExpr) -> u128 {
        let mut st: Vec<u128> = Vec::with_capacity(2);
        for op in &e.0 {
            match *op {
                ConstOp::StructNew(t) | ConstOp::StructNewDefault(t) => {
                    let id = d.type_ids.get(t as usize).copied().unwrap_or(u32::MAX);
                    let fs = match self.types.defs.get(id as usize).map(|x| &x.comp) {
                        Some(super::CompType::Struct(fs)) => fs.clone(),
                        _ => Vec::new(),
                    };
                    let mut data = Vec::new();
                    if let ConstOp::StructNew(_) = op {
                        let at = st.len().saturating_sub(fs.len());
                        let vals = st.split_off(at);
                        for (f, v) in fs.iter().zip(vals) {
                            data.push(pack_slot(f.storage, v as u64));
                            if storage_width(f.storage) == 2 {
                                data.push((v >> 64) as u64);
                            }
                        }
                    } else {
                        for f in &fs {
                            default_slots(f.storage, &mut data);
                        }
                    }
                    let a = super::gc::place(
                        &mut self.gc_objs,
                        &mut self.slots.gc_objs,
                        GcObj { ty: id, data },
                    );
                    st.push(u128::from(super::anyref::OBJ | u64::from(a)));
                }
                ConstOp::ArrayNew(t)
                | ConstOp::ArrayNewDefault(t)
                | ConstOp::ArrayNewFixed(t, _) => {
                    let id = d.type_ids.get(t as usize).copied().unwrap_or(u32::MAX);
                    let sto = array_storage(&self.types, id);
                    let cap = MAX_ARRAY_SLOTS
                        .min(self.limits.max_mem_pages as usize * PAGE_SIZE / 8)
                        / storage_width(sto);
                    let w = storage_width(sto);
                    let push = |data: &mut Vec<u64>, v: u128| {
                        data.push(pack_slot(sto, v as u64));
                        if w == 2 {
                            data.push((v >> 64) as u64);
                        }
                    };
                    let mut data = Vec::new();
                    match *op {
                        ConstOp::ArrayNewFixed(_, n) => {
                            let at = st.len().saturating_sub(n as usize);
                            for v in st.split_off(at) {
                                push(&mut data, v);
                            }
                        }
                        ConstOp::ArrayNew(_) => {
                            let n = (st.pop().unwrap_or(0) as u32 as usize).min(cap);
                            let v = st.pop().unwrap_or(0);
                            for _ in 0..n {
                                push(&mut data, v);
                            }
                        }
                        _ => {
                            let n = (st.pop().unwrap_or(0) as u32 as usize).min(cap);
                            for _ in 0..n {
                                default_slots(sto, &mut data);
                            }
                        }
                    }
                    let a = super::gc::place(
                        &mut self.gc_objs,
                        &mut self.slots.gc_objs,
                        GcObj { ty: id, data },
                    );
                    st.push(u128::from(super::anyref::OBJ | u64::from(a)));
                }
                ConstOp::RefI31 => {
                    let v = st.pop().unwrap_or(0) as u32;
                    st.push(u128::from(super::anyref::i31(v)));
                }
                ConstOp::AnyConvertExtern | ConstOp::ExternConvertAny => {
                    let v = st.pop().unwrap_or(u128::from(NULL_REF)) as u64;
                    st.push(u128::from(if v == NULL_REF {
                        v
                    } else if let ConstOp::AnyConvertExtern = op {
                        super::anyref::internalize(v)
                    } else {
                        super::anyref::externalize(v)
                    }));
                }
                ConstOp::Const(_, v) => st.push(v),
                ConstOp::RefNull(_) => st.push(u128::from(NULL_REF)),
                ConstOp::RefFunc(f) => st.push(u128::from(d.funcs[f as usize])),
                ConstOp::GlobalGet(g) => st.push(self.globals[d.globals[g as usize] as usize].val),
                ConstOp::Arith(op) => {
                    let b = st.pop().unwrap_or(0);
                    let a = st.pop().unwrap_or(0);
                    st.push(u128::from(num::binary(op, a as u64, b as u64).unwrap_or(0)));
                }
            }
        }
        st.pop().unwrap_or(0)
    }

    /// Instantiates `module` against `imports` (one [`Extern`] per import, in
    /// declaration order): allocates its entities, applies active segments
    /// and runs the start function (host imports dispatch through `host`).
    /// Returns the new instance's index.
    ///
    /// # Errors
    /// [`InstantiateError::Link`] if the imports don't match;
    /// [`InstantiateError::Trap`] if segment initialization or the start
    /// function traps (entities allocated before the trap stay in the store,
    /// as the spec requires).
    pub fn instantiate(
        &mut self,
        module: M,
        imports: &[Extern],
        host: ImportHost,
    ) -> Result<u32, InstantiateError> {
        let mut h = |i: usize, a: &[Val], _: &mut HostMemories| host(i, a);
        self.instantiate_with_memories(module, imports, &mut h)
    }

    /// [`instantiate`](Self::instantiate) with a host dispatcher that can
    /// access the store's memories during host calls.
    ///
    /// # Errors
    /// As [`instantiate`](Self::instantiate).
    pub fn instantiate_with_memories(
        &mut self,
        module: M,
        imports: &[Extern],
        host: MemHost,
    ) -> Result<u32, InstantiateError> {
        let mut h = |i: usize, a: &[Val], s: &mut Store<M>| match lone_agent_atomic(i) {
            Some(r) => Ok(r),
            None => host(i, a, &mut HostMemories(&mut s.mems)),
        };
        self.instantiate_reentrant(module, imports, &mut h)
    }

    /// [`instantiate`](Self::instantiate) with a re-entrant host dispatcher
    /// (see [`StoreHost`]).
    ///
    /// # Errors
    /// As [`instantiate`](Self::instantiate).
    pub fn instantiate_reentrant(
        &mut self,
        module: M,
        imports: &[Extern],
        host: StoreHost<M>,
    ) -> Result<u32, InstantiateError> {
        let m: &Module = &module;
        if imports.len() != m.imports.len() {
            return Err(InstantiateError::Link(WasmRtError("import count mismatch")));
        }
        // Imported memories the host holds come back first: their size is
        // checked against the import, and data segments may write them.
        for ext in imports {
            if let Extern::Memory(a) = *ext {
                self.fault_in(a, host).map_err(InstantiateError::Trap)?;
            }
        }
        let mut d = InstData {
            type_ids: self.types.intern_module(m),
            ..InstData::default()
        };
        for (imp, ext) in m.imports.iter().zip(imports) {
            self.check_import(m, &d.type_ids, &imp.desc, *ext)
                .map_err(InstantiateError::Link)?;
            match *ext {
                Extern::Func(a) => d.funcs.push(a),
                Extern::Table(a) => d.tables.push(a),
                Extern::Memory(a) => d.mems.push(a),
                Extern::Global(a) => d.globals.push(a),
                Extern::Tag(a) => d.tags.push(a),
            }
        }
        let inst = self.reserve_instance();
        for (i, &t) in m.funcs[m.n_func_imports..].iter().enumerate() {
            let f = FuncInst::Wasm {
                inst,
                code: i as u32,
                ty: Self::canon_ft(&d.type_ids, &m.types[t as usize]),
                type_id: d.type_ids[t as usize],
            };
            d.funcs
                .push(super::gc::place(&mut self.funcs, &mut self.slots.funcs, f));
        }
        for (k, t) in m.tables[m.n_table_imports..].iter().enumerate() {
            if t.min > u64::from(self.limits.max_table_elems) || t.min > u64::from(u32::MAX) {
                return Err(InstantiateError::Trap(WasmRtError(
                    "table size exceeds limit",
                )));
            }
            let init = match m.table_inits.get(k).and_then(Option::as_ref) {
                Some(e) => self.eval_const(&d, e) as u64,
                None => NULL_REF,
            };
            let ti = TableInst {
                elems: vec![init; t.min as usize],
                ty: Self::canon_vt(&d.type_ids, t.elem),
                max: t.max,
                addr64: t.addr64,
            };
            d.tables.push(super::gc::place(
                &mut self.tables,
                &mut self.slots.tables,
                ti,
            ));
        }
        for mt in &m.mems[m.n_mem_imports..] {
            let mem = new_memory(*mt, &self.limits).map_err(InstantiateError::Trap)?;
            self.mem_allocated += mem.len();
            d.mems
                .push(super::gc::place(&mut self.mems, &mut self.slots.mems, mem));
        }
        for (i, init) in m.global_inits.iter().enumerate() {
            let val = self.eval_const(&d, init);
            let gt = m.globals[m.n_global_imports + i];
            let g = GlobalInst {
                val,
                ty: GlobalType {
                    ty: Self::canon_vt(&d.type_ids, gt.ty),
                    mutable: gt.mutable,
                },
            };
            d.globals.push(super::gc::place(
                &mut self.globals,
                &mut self.slots.globals,
                g,
            ));
        }
        for &t in &m.tags[m.n_tag_imports..] {
            let ti = TagInst {
                ty: Self::canon_ft(&d.type_ids, &m.types[t as usize]),
            };
            d.tags
                .push(super::gc::place(&mut self.tags, &mut self.slots.tags, ti));
        }
        for e in &m.elems {
            let items = e
                .items
                .iter()
                .map(|x| self.eval_const(&d, x) as u64)
                .collect();
            let ei = ElemInst {
                items,
                ty: Self::canon_vt(&d.type_ids, e.ty),
            };
            d.elems
                .push(super::gc::place(&mut self.elems, &mut self.slots.elems, ei));
        }
        for ds in &m.datas {
            let bytes = ds.bytes.clone();
            d.datas.push(super::gc::place(
                &mut self.datas,
                &mut self.slots.datas,
                bytes,
            ));
        }
        // Active segment offsets are evaluated now (globals are final).
        // (An offset has its table's or memory's address type.)
        let elem_offsets: Vec<Option<(u32, u64)>> = m
            .elems
            .iter()
            .map(|e| match &e.mode {
                ElemMode::Active { table, offset } => {
                    let v = self.eval_const(&d, offset) as u64;
                    let a64 = self.tables[d.tables[*table as usize] as usize].addr64;
                    Some((*table, if a64 { v } else { u64::from(v as u32) }))
                }
                _ => None,
            })
            .collect();
        let data_offsets: Vec<Option<(u32, u64)>> = m
            .datas
            .iter()
            .map(|ds| match &ds.mode {
                DataMode::Active { mem, offset } => {
                    let v = self.eval_const(&d, offset) as u64;
                    let a64 = self.mems[d.mems[*mem as usize] as usize].addr64;
                    Some((*mem, if a64 { v } else { u64::from(v as u32) }))
                }
                DataMode::Passive => None,
            })
            .collect();
        let start = m.start;
        let declarative: Vec<bool> = m
            .elems
            .iter()
            .map(|e| matches!(e.mode, ElemMode::Declarative))
            .collect();
        self.instances[inst as usize] = d;
        self.modules[inst as usize] = Some(module);

        for (i, off) in elem_offsets.iter().enumerate() {
            if let Some((table, offset)) = *off {
                let n = self.elems[self.instances[inst as usize].elems[i] as usize]
                    .items
                    .len() as u32;
                self.table_init(inst, table, i as u32, offset, 0, n)
                    .map_err(InstantiateError::Trap)?;
                self.drop_elem(inst, i as u32);
            } else if declarative[i] {
                self.drop_elem(inst, i as u32);
            }
        }
        for (i, off) in data_offsets.iter().enumerate() {
            if let Some((mem, offset)) = *off {
                let n = self.datas[self.instances[inst as usize].datas[i] as usize].len() as u32;
                self.memory_init(inst, mem, i as u32, offset, 0, n)
                    .map_err(InstantiateError::Trap)?;
                self.drop_data(inst, i as u32);
            }
        }
        if let Some(s) = start {
            let addr = self.instances[inst as usize].funcs[s as usize];
            self.invoke_reentrant(addr, &[], host)
                .map_err(InstantiateError::Trap)?;
        }
        Ok(inst)
    }

    fn drop_elem(&mut self, inst: u32, e: u32) {
        let a = self.instances[inst as usize].elems[e as usize];
        self.elems[a as usize].items = Vec::new();
    }

    fn drop_data(&mut self, inst: u32, x: u32) {
        let a = self.instances[inst as usize].datas[x as usize];
        self.datas[a as usize] = Vec::new();
    }

    fn table_init(
        &mut self,
        inst: u32,
        table: u32,
        elem: u32,
        d: u64,
        s: u32,
        n: u32,
    ) -> Result<(), WasmRtError> {
        let di = &self.instances[inst as usize];
        let ta = di.tables[table as usize] as usize;
        let ea = di.elems[elem as usize] as usize;
        table_init(&mut self.tables[ta], &self.elems[ea], d, s, n)
    }

    fn memory_init(
        &mut self,
        inst: u32,
        mem: u32,
        x: u32,
        d: u64,
        s: u32,
        n: u32,
    ) -> Result<(), WasmRtError> {
        let di = &self.instances[inst as usize];
        let ma = di.mems[mem as usize] as usize;
        let da = di.datas[x as usize] as usize;
        memory_init(&mut self.mems[ma], &self.datas[da], d, s, n)
    }

    /// Invokes function `addr` with `args`, dispatching host functions through
    /// `host`. The arguments must match the function's parameter types.
    ///
    /// # Errors
    /// A type mismatch, or a trap.
    pub fn invoke(
        &mut self,
        addr: u32,
        args: &[Val],
        host: ImportHost,
    ) -> Result<Vec<Val>, WasmRtError> {
        let mut h = |i: usize, a: &[Val], _: &mut HostMemories| host(i, a);
        self.invoke_with_memories(addr, args, &mut h)
    }

    /// [`invoke`](Self::invoke) with a host dispatcher that can access the
    /// store's memories during host calls.
    ///
    /// # Errors
    /// A type mismatch, or a trap.
    pub fn invoke_with_memories(
        &mut self,
        addr: u32,
        args: &[Val],
        host: MemHost,
    ) -> Result<Vec<Val>, WasmRtError> {
        let mut h = |i: usize, a: &[Val], s: &mut Store<M>| match lone_agent_atomic(i) {
            Some(r) => Ok(r),
            None => host(i, a, &mut HostMemories(&mut s.mems)),
        };
        self.invoke_reentrant(addr, args, &mut h)
    }

    /// [`invoke`](Self::invoke) with a re-entrant host dispatcher (see
    /// [`StoreHost`]): a host function may call back into this store.
    ///
    /// # Errors
    /// A type mismatch, or a trap.
    pub fn invoke_reentrant(
        &mut self,
        addr: u32,
        args: &[Val],
        host: StoreHost<M>,
    ) -> Result<Vec<Val>, WasmRtError> {
        let (results, mut stack) = self.entry_stack(addr, args)?;
        match self.execute(addr, &mut stack, host) {
            Ok(()) => {}
            // (Only a suspendable activation may suspend.)
            Err(e) if e.0 == SUSPEND => {
                self.suspended_state = None;
                return trap("cannot suspend this activation");
            }
            Err(e) => return Err(e),
        }
        Self::results_of(&results, &stack)
    }

    /// [`invoke_reentrant`](Self::invoke_reentrant) for an activation that
    /// may suspend (JS Promise Integration): when a host function returns
    /// [`SUSPEND`], the activation stops there and comes back as
    /// [`Run::Suspended`], for [`resume`](Self::resume).
    ///
    /// # Errors
    /// A type mismatch, or a trap.
    pub fn invoke_suspendable(
        &mut self,
        addr: u32,
        args: &[Val],
        host: StoreHost<M>,
    ) -> Result<Run, WasmRtError> {
        let (results, mut stack) = self.entry_stack(addr, args)?;
        match self.execute(addr, &mut stack, host) {
            Ok(()) => Ok(Run::Done(Self::results_of(&results, &stack)?)),
            Err(e) if e.0 == SUSPEND => match self.suspended_state.take() {
                Some(st) => Ok(Run::Suspended(Box::new(Self::package(st, stack, results)))),
                None => trap("cannot suspend this activation"),
            },
            Err(e) => Err(e),
        }
    }

    /// Continues a suspended activation with the outcome of the host call
    /// that suspended it: its results (type-checked against
    /// [`Suspended::host_results`]), or an exception (a store exception
    /// address) raised at the call. It may suspend again.
    ///
    /// # Errors
    /// A result type mismatch, or a trap.
    // (Boxed as `Run::Suspended` hands it out: a suspended activation is
    // large, and the host keeps it boxed while it waits.)
    #[allow(clippy::boxed_local)]
    pub fn resume(
        &mut self,
        s: Box<Suspended>,
        outcome: Result<Vec<Val>, u32>,
        host: StoreHost<M>,
    ) -> Result<Run, WasmRtError> {
        let Suspended {
            mut st,
            mut stack,
            results,
            host_results,
            tail,
        } = *s;
        let thrown = match outcome {
            Ok(vals) => {
                if vals.len() != host_results.len()
                    || vals.iter().zip(&host_results).any(|(v, t)| !v.fits(*t))
                {
                    return trap("host function returned the wrong result types");
                }
                for v in &vals {
                    v.push_slots(&mut stack);
                }
                None
            }
            Err(exn) => Some(exn),
        };
        let r = match self.after_host_call(&mut st, tail, thrown) {
            Ok(true) => self.drive(&mut st, &mut stack, host),
            Ok(false) => Ok(()),
            Err(e) => Err(e),
        };
        match r {
            Ok(()) => Ok(Run::Done(Self::results_of(&results, &stack)?)),
            Err(e) if e.0 == SUSPEND => {
                Ok(Run::Suspended(Box::new(Self::package(st, stack, results))))
            }
            Err(e) => Err(e),
        }
    }

    /// A suspended activation's parts, bundled.
    fn package(st: ExecState, stack: Vec<u64>, results: Vec<ValType>) -> Suspended {
        let (host_results, tail) = st.pending.clone().unwrap_or_default();
        Suspended {
            st,
            stack,
            results,
            host_results,
            tail,
        }
    }

    /// Checks `args` against function `addr`'s type: its result types and
    /// the initial operand stack.
    fn entry_stack(
        &self,
        addr: u32,
        args: &[Val],
    ) -> Result<(Vec<ValType>, Vec<u64>), WasmRtError> {
        let ty = self
            .funcs
            .get(addr as usize)
            .ok_or(WasmRtError("no such function"))?
            .ty();
        if args.len() != ty.params.len() {
            return trap("argument count mismatch");
        }
        if args.iter().zip(&ty.params).any(|(a, t)| !a.fits(*t)) {
            return trap("argument type mismatch");
        }
        let mut stack: Vec<u64> = Vec::with_capacity(args.len());
        for a in args {
            a.push_slots(&mut stack);
        }
        Ok((ty.results.clone(), stack))
    }

    /// The results of types `results` on top of `stack`.
    fn results_of(results: &[ValType], stack: &[u64]) -> Result<Vec<Val>, WasmRtError> {
        let n: usize = results.iter().map(|t| t.width()).sum();
        if stack.len() < n {
            return trap("missing results");
        }
        Ok(vals_from_slots(results, &stack[stack.len() - n..]))
    }

    /// Runs function `entry` whose arguments are on top of `stack`, leaving
    /// its results there. The interpreter loop ([`run`](Self::run)) returns to
    /// this driver for every host call, so the host gets the whole store and
    /// may re-enter it; the suspended activation is plain indices. On a
    /// [`SUSPEND`] the activation's state is left in
    /// `self.suspended_state` (for [`invoke_suspendable`](Self::invoke_suspendable)).
    fn execute(
        &mut self,
        entry: u32,
        stack: &mut Vec<u64>,
        host: StoreHost<M>,
    ) -> Result<(), WasmRtError> {
        let (inst, code) = match &self.funcs[entry as usize] {
            FuncInst::Host { id, ty, .. } => {
                let (id, ty) = (*id, ty.clone());
                return call_host(id, &ty, stack, host, self);
            }
            FuncInst::Wasm { inst, code, .. } => (*inst, *code),
        };
        let Some(c) = self.modules[inst as usize]
            .as_deref()
            .and_then(|m| m.code.get(code as usize))
        else {
            return trap("no such function");
        };
        if stack.len() + c.local_init.len() > MAX_STACK_SLOTS {
            return trap("call stack exhausted");
        }
        let fp = (stack.len() - c.n_params as usize) as u32;
        stack.extend_from_slice(&c.local_init);
        let mut st = ExecState {
            frames: Vec::new(),
            inst,
            code,
            pc: 0,
            fp,
            fuel: self.limits.fuel.unwrap_or(u64::MAX),
            throwing: None,
            atomics: 0,
            pending: None,
        };
        let r = self.drive(&mut st, stack, host);
        if matches!(&r, Err(e) if e.0 == SUSPEND) {
            self.suspended_state = Some(st);
        }
        r
    }

    /// After a host call returned (its results pushed) or threw `thrown`:
    /// a tail call's frame is popped (its results are the caller's), and the
    /// exception is set to be raised where control now is. `false` when the
    /// activation is over (a tail call from the entry frame returned).
    fn after_host_call(
        &mut self,
        st: &mut ExecState,
        tail: bool,
        thrown: Option<u32>,
    ) -> Result<bool, WasmRtError> {
        if tail {
            match st.frames.pop() {
                None if thrown.is_some() => {
                    self.exception = thrown;
                    return trap(EXCEPTION);
                }
                None => return Ok(false),
                Some(f) => {
                    st.inst = f.inst;
                    st.code = f.code;
                    st.pc = f.pc;
                    st.fp = f.fp;
                }
            }
        }
        st.throwing = thrown;
        Ok(true)
    }

    /// The driver loop of [`execute`](Self::execute): runs `st` to the end,
    /// serving every host call, fault and atomic in between.
    fn drive(
        &mut self,
        st: &mut ExecState,
        stack: &mut Vec<u64>,
        host: StoreHost<M>,
    ) -> Result<(), WasmRtError> {
        loop {
            let (addr, tail) = match self.run(st, stack)? {
                Suspend::Done => return Ok(()),
                Suspend::Host(addr, tail) => (addr, tail),
                Suspend::Fault => {
                    let mems = self.instances[st.inst as usize].mems.clone();
                    for a in mems {
                        self.fault_in(a, host)?;
                    }
                    continue;
                }
                Suspend::Atomic(id, args) => {
                    let r = host(id, &args, self)?;
                    match (id, r.as_slice()) {
                        (HOST_ATOMIC_YIELD, _) => {}
                        (_, [Val::I32(v)]) => stack.push(u64::from(*v as u32)),
                        _ => return trap("host function returned the wrong result types"),
                    }
                    continue;
                }
            };
            let FuncInst::Host { id, ty, .. } = &self.funcs[addr as usize] else {
                return trap("not a host function");
            };
            let (id, ty) = (*id, ty.clone());
            let r = call_host(id, &ty, stack, host, self);
            // A host function threw a wasm exception: raise it at the call
            // (a tail call's frame is gone: at its caller's call).
            let thrown = match r {
                Ok(()) => None,
                Err(e) if e.0 == EXCEPTION && self.exception.is_some() => self.exception.take(),
                Err(e) if e.0 == SUSPEND => {
                    st.pending = Some((ty.results.clone(), tail));
                    return Err(e);
                }
                Err(e) => return Err(e),
            };
            // A tail call to a host function: its results are this frame's.
            if !self.after_host_call(st, tail, thrown)? {
                return Ok(());
            }
        }
    }

    /// Asks `host` for the bytes of memory `addr` if the host holds them
    /// (a [`HOST_MEMORY_FAULT`] call).
    fn fault_in(&mut self, addr: u32, host: StoreHost<M>) -> Result<(), WasmRtError> {
        if self.mems.get(addr as usize).is_some_and(|m| m.external) {
            host(HOST_MEMORY_FAULT, &[Val::I32(addr as i32)], self)?;
            if self.mems[addr as usize].external {
                return trap("memory unavailable");
            }
        }
        Ok(())
    }

    /// The interpreter loop: runs the activation `st` until it returns
    /// ([`Suspend::Done`]), calls a host function ([`Suspend::Host`], with
    /// the arguments on top of `stack`) or needs a memory the host holds
    /// ([`Suspend::Fault`]); `st` is saved for resumption.
    #[allow(clippy::too_many_lines)]
    fn run(&mut self, st: &mut ExecState, stack: &mut Vec<u64>) -> Result<Suspend, WasmRtError> {
        let Store {
            modules,
            instances,
            funcs,
            tables,
            mems,
            globals,
            elems,
            datas,
            tags,
            exns,
            exception,
            limits,
            slots,
            mem_allocated,
            types,
            gc_objs,
            suspended_state: _,
        } = self;
        let limits = *limits;
        let metered = limits.fuel.is_some();
        let mut fuel = st.fuel;
        let max_depth = limits.max_call_depth.max(1) as usize;
        let frames = &mut st.frames;
        let mut inst = st.inst as usize;
        let mut code_idx = st.code as usize;
        let mut module: &Module = match modules[inst].as_deref() {
            Some(m) => m,
            None => return trap("no such instance"),
        };
        let mut code = &module.code[code_idx];
        let mut idata = &instances[inst];
        let mut fp = st.fp as usize;
        let mut pc = st.pc as usize;

        macro_rules! pop {
            () => {
                stack.pop().unwrap_or_default()
            };
        }
        macro_rules! save {
            () => {
                st.inst = inst as u32;
                st.code = code_idx as u32;
                st.pc = pc as u32;
                st.fp = fp as u32;
                st.fuel = fuel;
            };
        }
        macro_rules! mem {
            ($m:expr) => {
                &mut mems[idata.mems[$m as usize] as usize]
            };
        }
        // An operand of an address type: a full `i64` for a memory64 or
        // table64, else an `i32` (its slot's low half).
        macro_rules! addr {
            ($v:expr, $a64:expr) => {{
                let v: u64 = $v;
                if $a64 { v } else { u64::from(v as u32) }
            }};
        }
        macro_rules! branch {
            ($t:expr) => {{
                let t = $t;
                let dst = fp + t.height as usize;
                let keep = t.keep as usize;
                let len = stack.len();
                if keep != 0 && dst + keep != len {
                    stack.copy_within(len - keep..len, dst);
                }
                stack.truncate(dst + keep);
                pc = t.pc as usize;
            }};
        }
        // Raises exception `exn` at the current position: control moves to
        // the innermost matching handler (popping frames), or the exception
        // leaves the activation.
        macro_rules! unwind_to {
            ($exn:expr) => {{
                let exn: u32 = $exn;
                let mut pos = Pos {
                    inst,
                    code: code_idx,
                    pc,
                    fp,
                };
                if !unwind(modules, instances, exns, frames, &mut pos, stack, exn)? {
                    *exception = Some(exn);
                    return trap(EXCEPTION);
                }
                inst = pos.inst;
                code_idx = pos.code;
                pc = pos.pc;
                fp = pos.fp;
                module = instance_module(modules, inst)?;
                code = &module.code[code_idx];
                idata = &instances[inst];
                if host_holds(mems, idata) {
                    save!();
                    return Ok(Suspend::Fault);
                }
            }};
        }
        macro_rules! throw {
            ($exn:expr) => {{
                unwind_to!($exn);
                continue;
            }};
        }
        // A host function threw at the current position.
        if let Some(exn) = st.throwing.take() {
            unwind_to!(exn);
        }
        // Entering (or resuming) code whose memory the host holds: ask first.
        if host_holds(mems, idata) {
            return Ok(Suspend::Fault);
        }

        loop {
            if metered {
                fuel = match fuel.checked_sub(1) {
                    Some(f) => f,
                    None => return trap("out of fuel"),
                };
            }
            let op = code.ops[pc];
            pc += 1;
            match op {
                Op::Unreachable => return trap("unreachable"),
                Op::Br(t) => branch!(t),
                Op::BrIf(t) => {
                    if pop!() as u32 != 0 {
                        branch!(t);
                    }
                }
                Op::BrTable { start, len } => {
                    let i = pop!() as u32;
                    let k = if i < len - 1 { i } else { len - 1 };
                    let t = code.targets[(start + k) as usize];
                    branch!(t);
                }
                Op::IfFalse(target) => {
                    if pop!() as u32 == 0 {
                        pc = target as usize;
                    }
                }
                Op::Jump(target) => pc = target as usize,
                Op::Return => {
                    let n = code.n_results as usize;
                    let len = stack.len();
                    if n != 0 && fp + n != len {
                        stack.copy_within(len - n..len, fp);
                    }
                    stack.truncate(fp + n);
                    match frames.pop() {
                        None => return Ok(Suspend::Done),
                        Some(f) => {
                            let switched = f.inst as usize != inst;
                            inst = f.inst as usize;
                            code_idx = f.code as usize;
                            module = instance_module(modules, inst)?;
                            code = &module.code[code_idx];
                            idata = &instances[inst];
                            pc = f.pc as usize;
                            fp = f.fp as usize;
                            if switched && host_holds(mems, idata) {
                                save!();
                                return Ok(Suspend::Fault);
                            }
                        }
                    }
                }
                Op::Call(_)
                | Op::CallIndirect { .. }
                | Op::ReturnCall(_)
                | Op::ReturnCallIndirect { .. }
                | Op::CallRef(_)
                | Op::ReturnCallRef(_) => {
                    let tail = matches!(
                        op,
                        Op::ReturnCall(_) | Op::ReturnCallIndirect { .. } | Op::ReturnCallRef(_)
                    );
                    let addr = if let Op::Call(f) | Op::ReturnCall(f) = op {
                        idata.funcs[f as usize]
                    } else if let Op::CallRef(_) | Op::ReturnCallRef(_) = op {
                        let f = pop!();
                        if f == NULL_REF {
                            return trap("null function reference");
                        }
                        f as u32
                    } else if let Op::CallIndirect { ty, table }
                    | Op::ReturnCallIndirect { ty, table } = op
                    {
                        let i = pop!();
                        let t = &tables[idata.tables[table as usize] as usize];
                        let i = addr!(i, t.addr64);
                        let slot = *usize::try_from(i)
                            .ok()
                            .and_then(|i| t.elems.get(i))
                            .ok_or(WasmRtError("undefined element"))?;
                        if slot == NULL_REF {
                            return trap("uninitialized element");
                        }
                        let a = slot as u32;
                        if !types.sub(funcs[a as usize].type_id(), idata.type_ids[ty as usize]) {
                            return trap("indirect call type mismatch");
                        }
                        a
                    } else {
                        0
                    };
                    if tail {
                        // Drop the current frame: slide the callee's arguments
                        // down to this frame's base.
                        let n: usize = funcs[addr as usize]
                            .ty()
                            .params
                            .iter()
                            .map(|t| t.width())
                            .sum();
                        let len = stack.len();
                        if n != 0 && fp + n != len {
                            stack.copy_within(len - n..len, fp);
                        }
                        stack.truncate(fp + n);
                    }
                    match &funcs[addr as usize] {
                        FuncInst::Host { .. } => {
                            save!();
                            return Ok(Suspend::Host(addr, tail));
                        }
                        FuncInst::Wasm {
                            inst: ni, code: nc, ..
                        } if tail => {
                            let switched = *ni as usize != inst;
                            inst = *ni as usize;
                            code_idx = *nc as usize;
                            module = instance_module(modules, inst)?;
                            code = &module.code[code_idx];
                            idata = &instances[inst];
                            if stack.len() + code.local_init.len() > MAX_STACK_SLOTS {
                                return trap("call stack exhausted");
                            }
                            stack.extend_from_slice(&code.local_init);
                            pc = 0;
                            if switched && host_holds(mems, idata) {
                                save!();
                                return Ok(Suspend::Fault);
                            }
                        }
                        FuncInst::Wasm {
                            inst: ni, code: nc, ..
                        } => {
                            if frames.len() + 1 >= max_depth {
                                return trap("call stack exhausted");
                            }
                            frames.push(Frame {
                                inst: inst as u32,
                                code: code_idx as u32,
                                pc: pc as u32,
                                fp: fp as u32,
                            });
                            let switched = *ni as usize != inst;
                            inst = *ni as usize;
                            code_idx = *nc as usize;
                            module = instance_module(modules, inst)?;
                            code = &module.code[code_idx];
                            idata = &instances[inst];
                            fp = stack.len() - code.n_params as usize;
                            if stack.len() + code.local_init.len() > MAX_STACK_SLOTS {
                                return trap("call stack exhausted");
                            }
                            stack.extend_from_slice(&code.local_init);
                            pc = 0;
                            if switched && host_holds(mems, idata) {
                                save!();
                                return Ok(Suspend::Fault);
                            }
                        }
                    }
                }
                Op::Drop => {
                    stack.pop();
                }
                Op::RefAsNonNull => {
                    if stack.last() == Some(&NULL_REF) {
                        return trap("null reference");
                    }
                }
                Op::BrOnNull(t) => {
                    if stack.last() == Some(&NULL_REF) {
                        stack.pop();
                        branch!(t);
                    }
                }
                Op::BrOnNonNull(t) => {
                    if stack.last() == Some(&NULL_REF) {
                        stack.pop();
                    } else {
                        branch!(t);
                    }
                }
                Op::Select => {
                    let c = pop!() as u32;
                    let b = pop!();
                    if c == 0
                        && let Some(top) = stack.last_mut()
                    {
                        *top = b;
                    }
                }
                Op::LocalGet(i) => {
                    let v = stack[fp + i as usize];
                    stack.push(v);
                }
                Op::LocalSet(i) => {
                    let v = pop!();
                    stack[fp + i as usize] = v;
                }
                Op::LocalTee(i) => {
                    let v = *stack.last().unwrap_or(&0);
                    stack[fp + i as usize] = v;
                }
                Op::GlobalGet(i) => {
                    stack.push(globals[idata.globals[i as usize] as usize].val as u64);
                }
                Op::GlobalSet(i) => {
                    let v = pop!();
                    globals[idata.globals[i as usize] as usize].val = u128::from(v);
                }
                Op::TableGet(t) => {
                    let i = pop!();
                    let tb = &tables[idata.tables[t as usize] as usize];
                    let i = addr!(i, tb.addr64);
                    let v = *usize::try_from(i)
                        .ok()
                        .and_then(|i| tb.elems.get(i))
                        .ok_or(WasmRtError("out of bounds table access"))?;
                    stack.push(v);
                }
                Op::TableSet(t) => {
                    let v = pop!();
                    let i = pop!();
                    let tb = &mut tables[idata.tables[t as usize] as usize];
                    let i = addr!(i, tb.addr64);
                    *usize::try_from(i)
                        .ok()
                        .and_then(|i| tb.elems.get_mut(i))
                        .ok_or(WasmRtError("out of bounds table access"))? = v;
                }
                Op::MemOob => return trap("out of bounds memory access"),
                Op::Load(ma) => {
                    let base = pop!();
                    let m = &mems[idata.mems[ma.mem as usize] as usize];
                    let ea = addr!(base, m.addr64).saturating_add(u64::from(ma.offset));
                    let size: u64 = match ma.op {
                        0x29 | 0x2b => 8,
                        0x28 | 0x2a | 0x34 | 0x35 => 4,
                        0x2e | 0x2f | 0x32 | 0x33 => 2,
                        _ => 1,
                    };
                    if ea.saturating_add(size) > m.len() as u64 {
                        return trap("out of bounds memory access");
                    }
                    let a = ea as usize;
                    let mut buf = [0u8; 8];
                    if !m.read(a, &mut buf[..size as usize]) {
                        return trap("out of bounds memory access");
                    }
                    let raw = u64::from_le_bytes(buf);
                    let v = match ma.op {
                        0x2c => u64::from(raw as u8 as i8 as i32 as u32),
                        0x2e => u64::from(raw as u16 as i16 as i32 as u32),
                        0x30 => raw as u8 as i8 as i64 as u64,
                        0x32 => raw as u16 as i16 as i64 as u64,
                        0x34 => raw as u32 as i32 as i64 as u64,
                        _ => raw,
                    };
                    stack.push(v);
                }
                Op::Store(ma) => {
                    let v = pop!();
                    let base = pop!();
                    let m = mem!(ma.mem);
                    let ea = addr!(base, m.addr64).saturating_add(u64::from(ma.offset));
                    let size: usize = match ma.op {
                        0x37 | 0x39 => 8,
                        0x36 | 0x38 | 0x3e => 4,
                        0x3b | 0x3d => 2,
                        _ => 1,
                    };
                    if ea.saturating_add(size as u64) > m.len() as u64
                        || !m.write(ea as usize, &v.to_le_bytes()[..size])
                    {
                        return trap("out of bounds memory access");
                    }
                }
                Op::Atomic(ma) => {
                    let sub = ma.op;
                    let size = atomic_size(sub);
                    // Operands above the address: wait (expected, timeout),
                    // cmpxchg (expected, replacement), loads none, the rest
                    // one (notify's count, the stored/operand value).
                    let (b, c) = match sub {
                        1 | 2 | 0x48..=0x4e => {
                            let c = pop!();
                            (pop!(), c)
                        }
                        0x10..=0x16 => (0, 0),
                        _ => (pop!(), 0),
                    };
                    let base = pop!();
                    let mem_addr = idata.mems[ma.mem as usize];
                    let m = &mut mems[mem_addr as usize];
                    let ea = addr!(base, m.addr64).saturating_add(u64::from(ma.offset));
                    if ea % size as u64 != 0 {
                        return trap("unaligned atomic");
                    }
                    // (`ea` saturates on memory64, so the end can overflow.)
                    if ea
                        .checked_add(size as u64)
                        .is_none_or(|end| end > m.len() as u64)
                    {
                        return trap("out of bounds memory access");
                    }
                    let a = ea as usize;
                    let shared = m.shared.is_some();
                    let mask = if size == 8 {
                        u64::MAX
                    } else {
                        (1u64 << (size * 8)) - 1
                    };
                    // The value an RMW / store / cmpxchg writes over `old`
                    // (`None`: nothing — a failed cmpxchg, or no write).
                    let op = |old: u64| -> Option<u64> {
                        match sub {
                            0x17..=0x1d => Some(b & mask),
                            0x48..=0x4e => (old == b & mask).then_some(c & mask),
                            0x1e..=0x47 => Some(
                                match (sub - 0x1e) / 7 {
                                    0 => old.wrapping_add(b),
                                    1 => old.wrapping_sub(b),
                                    2 => old & b,
                                    3 => old | b,
                                    4 => old ^ b,
                                    _ => b,
                                } & mask,
                            ),
                            _ => None,
                        }
                    };
                    let writes = matches!(sub, 0x17..=0x4e);
                    // One indivisible access: on a shared memory a
                    // sequentially consistent load or RMW of the block (other
                    // threads may be at it too); on an unshared one plain
                    // reads and writes.
                    let old = match &m.shared {
                        Some(blk) if writes => blk.0.atomic_rmw(a, size, op),
                        Some(blk) => blk.0.atomic_load(a, size),
                        None => {
                            let mut buf = [0u8; 8];
                            buf[..size].copy_from_slice(&m.data[a..a + size]);
                            let old = u64::from_le_bytes(buf);
                            if writes && let Some(v) = op(old) {
                                m.data[a..a + size].copy_from_slice(&v.to_le_bytes()[..size]);
                            }
                            Some(old)
                        }
                    }
                    .unwrap_or(0);
                    match sub {
                        // memory.atomic.notify: nobody can wait on an
                        // unshared memory.
                        0 => {
                            if shared && b as u32 != 0 {
                                save!();
                                return Ok(Suspend::Atomic(
                                    HOST_ATOMIC_NOTIFY,
                                    alloc::vec![
                                        Val::I32(mem_addr as i32),
                                        Val::I32(ea as u32 as i32),
                                        Val::I32(b as u32 as i32),
                                    ],
                                ));
                            }
                            stack.push(0);
                        }
                        // memory.atomic.wait32/64: 1 "not-equal", 2
                        // "timed-out" (a zero timeout), else the host blocks.
                        1 | 2 => {
                            if !shared {
                                return trap("expected shared memory");
                            }
                            if old != b & mask {
                                stack.push(1);
                            } else if c == 0 {
                                stack.push(2);
                            } else {
                                // The host parks only if the value still
                                // matches under its waiter-list lock (another
                                // thread may store and notify meanwhile).
                                save!();
                                return Ok(Suspend::Atomic(
                                    HOST_ATOMIC_WAIT,
                                    alloc::vec![
                                        Val::I32(mem_addr as i32),
                                        Val::I32(ea as u32 as i32),
                                        Val::I64(c as i64),
                                        Val::I64((b & mask) as i64),
                                        Val::I32(size as i32),
                                    ],
                                ));
                            }
                        }
                        // Stores push nothing; loads, RMWs and cmpxchg the
                        // old value.
                        0x17..=0x1d => {}
                        _ => stack.push(old),
                    }
                    if shared {
                        st.atomics += 1;
                        if st.atomics >= ATOMIC_YIELD_INTERVAL {
                            st.atomics = 0;
                            save!();
                            return Ok(Suspend::Atomic(HOST_ATOMIC_YIELD, Vec::new()));
                        }
                    }
                }
                Op::MemorySize(m) => {
                    stack.push((mems[idata.mems[m as usize] as usize].len() / PAGE_SIZE) as u64);
                }
                Op::MemoryGrow(m) => {
                    let mi = mem!(m);
                    let delta = addr!(pop!(), mi.addr64);
                    // (-1 of the address type on failure.)
                    let fail = if mi.addr64 {
                        u64::MAX
                    } else {
                        u64::from(u32::MAX)
                    };
                    let r = grow_memory(mi, delta, &limits).unwrap_or(fail);
                    if r != fail {
                        *mem_allocated += delta as usize * PAGE_SIZE;
                    }
                    stack.push(r);
                }
                Op::Const(v) => stack.push(v),
                Op::Num(o) => {
                    if num::is_binary(o) {
                        let b = pop!();
                        let a = pop!();
                        stack.push(num::binary(o, a, b)?);
                    } else {
                        let a = pop!();
                        stack.push(num::unary(o, a)?);
                    }
                }
                Op::TruncSat(s) => {
                    let a = pop!();
                    stack.push(num::trunc_sat(s, a));
                }
                Op::RefNull => stack.push(NULL_REF),
                Op::RefIsNull => {
                    let v = pop!();
                    stack.push(u64::from(v == NULL_REF));
                }
                Op::RefFunc(f) => stack.push(u64::from(idata.funcs[f as usize])),
                Op::RefI31 => {
                    let v = pop!() as u32;
                    stack.push(super::anyref::i31(v));
                }
                Op::I31Get(signed) => {
                    let v = pop!();
                    if v == NULL_REF {
                        return trap("null i31 reference");
                    }
                    let x = (v & 0x7fff_ffff) as u32;
                    let x = if signed {
                        ((x << 1) as i32 >> 1) as u32
                    } else {
                        x
                    };
                    stack.push(u64::from(x));
                }
                Op::RefEq => {
                    let b = pop!();
                    let a = pop!();
                    stack.push(u64::from(a == b));
                }
                Op::AnyConvertExtern => {
                    let v = pop!();
                    stack.push(if v == NULL_REF {
                        v
                    } else {
                        super::anyref::internalize(v)
                    });
                }
                Op::ExternConvertAny => {
                    let v = pop!();
                    stack.push(if v == NULL_REF {
                        v
                    } else {
                        super::anyref::externalize(v)
                    });
                }
                Op::RefTest(rt) | Op::RefCast(rt) => {
                    let rt = canon_rt(rt, &idata.type_ids);
                    let v = *stack.last().unwrap_or(&NULL_REF);
                    let ok = ref_matches(v, rt, funcs, gc_objs, types);
                    if let Op::RefTest(_) = op {
                        stack.pop();
                        stack.push(u64::from(ok));
                    } else if !ok {
                        return trap("cast failure");
                    }
                }
                Op::BrOnCast(i) => {
                    let cb = code.casts[i as usize];
                    let rt = canon_rt(cb.ty, &idata.type_ids);
                    let v = *stack.last().unwrap_or(&NULL_REF);
                    if ref_matches(v, rt, funcs, gc_objs, types) != cb.on_fail {
                        branch!(cb.target);
                    }
                }
                Op::StructNew(t) | Op::StructNewDefault(t) => {
                    let id = idata.type_ids[t as usize];
                    let Some(super::CompType::Struct(fs)) =
                        types.defs.get(id as usize).map(|d| &d.comp)
                    else {
                        return trap("not a struct type");
                    };
                    let mut data = Vec::new();
                    if let Op::StructNew(_) = op {
                        let n: usize = fs.iter().map(|f| storage_width(f.storage)).sum();
                        let at = stack.len().saturating_sub(n);
                        let mut k = at;
                        for f in fs {
                            let w = storage_width(f.storage);
                            data.push(pack_slot(f.storage, stack[k]));
                            if w == 2 {
                                data.push(stack[k + 1]);
                            }
                            k += w;
                        }
                        stack.truncate(at);
                    } else {
                        for f in fs {
                            default_slots(f.storage, &mut data);
                        }
                    }
                    let a = super::gc::place(gc_objs, &mut slots.gc_objs, GcObj { ty: id, data });
                    stack.push(super::anyref::OBJ | u64::from(a));
                }
                Op::StructGet { ty, field, signed } => {
                    let r = pop!();
                    if r == NULL_REF {
                        return trap("null structure reference");
                    }
                    let id = idata.type_ids[ty as usize];
                    let (off, st) = struct_field(types, id, field);
                    let o = &gc_objs[(r as u32) as usize];
                    stack.push(unpack_slot(st, o.data[off], signed));
                    if storage_width(st) == 2 {
                        stack.push(o.data[off + 1]);
                    }
                }
                Op::StructSet { ty, field } => {
                    let id = idata.type_ids[ty as usize];
                    let (off, st) = struct_field(types, id, field);
                    let w = storage_width(st);
                    let hi = if w == 2 { pop!() } else { 0 };
                    let lo = pop!();
                    let r = pop!();
                    if r == NULL_REF {
                        return trap("null structure reference");
                    }
                    let o = &mut gc_objs[(r as u32) as usize];
                    o.data[off] = pack_slot(st, lo);
                    if w == 2 {
                        o.data[off + 1] = hi;
                    }
                }
                Op::ArrayNew(t)
                | Op::ArrayNewDefault(t)
                | Op::ArrayNewFixed { ty: t, .. }
                | Op::ArrayNewData { ty: t, .. }
                | Op::ArrayNewElem { ty: t, .. } => {
                    let id = idata.type_ids[t as usize];
                    let st = array_storage(types, id);
                    let w = storage_width(st);
                    let data: Vec<u64> = match op {
                        Op::ArrayNewFixed { n, .. } => {
                            let at = stack.len().saturating_sub(n as usize * w);
                            let mut d = stack.split_off(at);
                            if w == 1 {
                                for x in &mut d {
                                    *x = pack_slot(st, *x);
                                }
                            }
                            d
                        }
                        Op::ArrayNew(_) | Op::ArrayNewDefault(_) => {
                            let n = pop!() as u32 as usize;
                            let mut init = Vec::with_capacity(2);
                            if let Op::ArrayNew(_) = op {
                                let hi = if w == 2 { pop!() } else { 0 };
                                init.push(pack_slot(st, pop!()));
                                if w == 2 {
                                    init.push(hi);
                                }
                            } else {
                                default_slots(st, &mut init);
                            }
                            // (Bounded like linear memory: no larger than
                            // the memory cap, in 8-byte slots.)
                            let cap =
                                MAX_ARRAY_SLOTS.min(limits.max_mem_pages as usize * PAGE_SIZE / 8);
                            if n.saturating_mul(w) > cap {
                                return trap("out of memory");
                            }
                            let mut d = Vec::new();
                            if d.try_reserve_exact(n * w).is_err() {
                                return trap("out of memory");
                            }
                            for _ in 0..n {
                                d.extend_from_slice(&init);
                            }
                            d
                        }
                        Op::ArrayNewData { seg, .. } => {
                            let n = pop!() as u32 as usize;
                            let s = pop!() as u32 as usize;
                            let bytes = &datas[idata.datas[seg as usize] as usize];
                            let z = storage_bytes(st);
                            let end = n.checked_mul(z).and_then(|x| x.checked_add(s));
                            if end.is_none_or(|e| e > bytes.len()) {
                                return trap("out of bounds memory access");
                            }
                            read_elems(&bytes[s..s + n * z], st)
                        }
                        Op::ArrayNewElem { seg, .. } => {
                            let n = pop!() as u32 as usize;
                            let s = pop!() as u32 as usize;
                            let items = &elems[idata.elems[seg as usize] as usize].items;
                            if s.checked_add(n).is_none_or(|e| e > items.len()) {
                                return trap("out of bounds table access");
                            }
                            items[s..s + n].to_vec()
                        }
                        _ => Vec::new(),
                    };
                    let a = super::gc::place(gc_objs, &mut slots.gc_objs, GcObj { ty: id, data });
                    stack.push(super::anyref::OBJ | u64::from(a));
                }
                Op::ArrayGet { ty, signed } => {
                    let i = pop!() as u32 as usize;
                    let r = pop!();
                    if r == NULL_REF {
                        return trap("null array reference");
                    }
                    let st = array_storage(types, idata.type_ids[ty as usize]);
                    let w = storage_width(st);
                    let o = &gc_objs[(r as u32) as usize];
                    if i >= o.data.len() / w {
                        return trap("out of bounds array access");
                    }
                    stack.push(unpack_slot(st, o.data[i * w], signed));
                    if w == 2 {
                        stack.push(o.data[i * w + 1]);
                    }
                }
                Op::ArraySet(ty) => {
                    let st = array_storage(types, idata.type_ids[ty as usize]);
                    let w = storage_width(st);
                    let hi = if w == 2 { pop!() } else { 0 };
                    let lo = pop!();
                    let i = pop!() as u32 as usize;
                    let r = pop!();
                    if r == NULL_REF {
                        return trap("null array reference");
                    }
                    let o = &mut gc_objs[(r as u32) as usize];
                    if i >= o.data.len() / w {
                        return trap("out of bounds array access");
                    }
                    o.data[i * w] = pack_slot(st, lo);
                    if w == 2 {
                        o.data[i * w + 1] = hi;
                    }
                }
                Op::ArrayLen => {
                    let r = pop!();
                    if r == NULL_REF {
                        return trap("null array reference");
                    }
                    let o = &gc_objs[(r as u32) as usize];
                    let w = storage_width(array_storage(types, o.ty));
                    stack.push((o.data.len() / w) as u64);
                }
                Op::ArrayFill(ty) => {
                    let st = array_storage(types, idata.type_ids[ty as usize]);
                    let w = storage_width(st);
                    let n = pop!() as u32 as usize;
                    let hi = if w == 2 { pop!() } else { 0 };
                    let lo = pack_slot(st, pop!());
                    let d = pop!() as u32 as usize;
                    let r = pop!();
                    if r == NULL_REF {
                        return trap("null array reference");
                    }
                    let o = &mut gc_objs[(r as u32) as usize];
                    if d.checked_add(n).is_none_or(|e| e > o.data.len() / w) {
                        return trap("out of bounds array access");
                    }
                    for k in d..d + n {
                        o.data[k * w] = lo;
                        if w == 2 {
                            o.data[k * w + 1] = hi;
                        }
                    }
                }
                Op::ArrayCopy { dst, .. } => {
                    let st = array_storage(types, idata.type_ids[dst as usize]);
                    let w = storage_width(st);
                    let n = pop!() as u32 as usize;
                    let s = pop!() as u32 as usize;
                    let sr = pop!();
                    let d = pop!() as u32 as usize;
                    let dr = pop!();
                    if sr == NULL_REF || dr == NULL_REF {
                        return trap("null array reference");
                    }
                    let (sa, da) = ((sr as u32) as usize, (dr as u32) as usize);
                    let slen = gc_objs[sa].data.len() / w;
                    let dlen = gc_objs[da].data.len() / w;
                    if s.checked_add(n).is_none_or(|e| e > slen)
                        || d.checked_add(n).is_none_or(|e| e > dlen)
                    {
                        return trap("out of bounds array access");
                    }
                    if sa == da {
                        gc_objs[da].data.copy_within(s * w..(s + n) * w, d * w);
                    } else {
                        let src: Vec<u64> = gc_objs[sa].data[s * w..(s + n) * w].to_vec();
                        gc_objs[da].data[d * w..(d + n) * w].copy_from_slice(&src);
                    }
                }
                Op::ArrayInitData { ty, seg } | Op::ArrayInitElem { ty, seg } => {
                    let st = array_storage(types, idata.type_ids[ty as usize]);
                    let w = storage_width(st);
                    let n = pop!() as u32 as usize;
                    let s = pop!() as u32 as usize;
                    let d = pop!() as u32 as usize;
                    let r = pop!();
                    if r == NULL_REF {
                        return trap("null array reference");
                    }
                    let alen = gc_objs[(r as u32) as usize].data.len() / w;
                    if d.checked_add(n).is_none_or(|e| e > alen) {
                        return trap("out of bounds array access");
                    }
                    let vals = if let Op::ArrayInitData { .. } = op {
                        let bytes = &datas[idata.datas[seg as usize] as usize];
                        let z = storage_bytes(st);
                        let end = n.checked_mul(z).and_then(|x| x.checked_add(s));
                        if end.is_none_or(|e| e > bytes.len()) {
                            return trap("out of bounds memory access");
                        }
                        read_elems(&bytes[s..s + n * z], st)
                    } else {
                        let items = &elems[idata.elems[seg as usize] as usize].items;
                        if s.checked_add(n).is_none_or(|e| e > items.len()) {
                            return trap("out of bounds table access");
                        }
                        items[s..s + n].to_vec()
                    };
                    gc_objs[(r as u32) as usize].data[d * w..(d + n) * w].copy_from_slice(&vals);
                }
                Op::MemoryInit { data: x, mem } => {
                    let n = pop!() as u32;
                    let s = pop!() as u32;
                    let d = pop!();
                    let da = idata.datas[x as usize] as usize;
                    let m = mem!(mem);
                    let d = addr!(d, m.addr64);
                    memory_init(m, &datas[da], d, s, n)?;
                }
                Op::DataDrop(x) => {
                    datas[idata.datas[x as usize] as usize] = Vec::new();
                }
                Op::MemoryCopy { dst, src } => {
                    let (da, sa) = (
                        idata.mems[dst as usize] as usize,
                        idata.mems[src as usize] as usize,
                    );
                    let (d64, s64) = (mems[da].addr64, mems[sa].addr64);
                    // (The count has the narrower of the two address types.)
                    let n = addr!(pop!(), d64 && s64);
                    let s = addr!(pop!(), s64);
                    let d = addr!(pop!(), d64);
                    if !fits(s, n, mems[sa].len()) || !fits(d, n, mems[da].len()) {
                        return trap("out of bounds memory access");
                    }
                    let (s, d, n) = (s as usize, d as usize, n as usize);
                    if same_bytes(&mems[da], &mems[sa]) {
                        match &mems[da].shared {
                            Some(b) => {
                                b.0.copy_within(s, d, n);
                            }
                            None => mems[da].data.copy_within(s..s + n, d),
                        }
                    } else if n != 0 {
                        let (dm, sm) = pair_mut(mems, da, sa);
                        match (dm.shared.is_none(), sm.plain()) {
                            (true, Some(src)) => {
                                dm.data[d..d + n].copy_from_slice(&src[s..s + n]);
                            }
                            _ => {
                                let mut tmp = alloc::vec![0u8; n];
                                sm.read(s, &mut tmp);
                                dm.write(d, &tmp);
                            }
                        }
                    }
                }
                Op::MemoryFill(m) => {
                    let n = pop!();
                    let v = pop!() as u8;
                    let d = pop!();
                    let m = mem!(m);
                    let (d, n) = (addr!(d, m.addr64), addr!(n, m.addr64));
                    if !fits(d, n, m.len()) || !m.fill(d as usize, n as usize, v) {
                        return trap("out of bounds memory access");
                    }
                }
                Op::TableInit { table, elem } => {
                    let n = pop!() as u32;
                    let s = pop!() as u32;
                    let d = pop!();
                    let ta = idata.tables[table as usize] as usize;
                    let ea = idata.elems[elem as usize] as usize;
                    let d = addr!(d, tables[ta].addr64);
                    table_init(&mut tables[ta], &elems[ea], d, s, n)?;
                }
                Op::ElemDrop(e) => {
                    elems[idata.elems[e as usize] as usize].items = Vec::new();
                }
                Op::Throw(x) => {
                    let tag = idata.tags[x as usize];
                    let n: usize = tags[tag as usize].ty.params.iter().map(|t| t.width()).sum();
                    let payload = stack.split_off(stack.len().saturating_sub(n));
                    let exn = super::gc::place(exns, &mut slots.exns, ExnInst { tag, payload });
                    throw!(exn);
                }
                Op::ThrowRef => {
                    let v = pop!();
                    if v == NULL_REF {
                        return trap("null exception reference");
                    }
                    throw!(v as u32);
                }
                Op::Rethrow(slot) => {
                    let v = stack[fp + slot as usize];
                    throw!(v as u32);
                }
                Op::TableCopy { dst, src } => {
                    let da = idata.tables[dst as usize] as usize;
                    let sa = idata.tables[src as usize] as usize;
                    let (d64, s64) = (tables[da].addr64, tables[sa].addr64);
                    let n = addr!(pop!(), d64 && s64);
                    let s = addr!(pop!(), s64);
                    let d = addr!(pop!(), d64);
                    if !fits(s, n, tables[sa].elems.len()) || !fits(d, n, tables[da].elems.len()) {
                        return trap("out of bounds table access");
                    }
                    if da == sa {
                        tables[da]
                            .elems
                            .copy_within(s as usize..(s + n) as usize, d as usize);
                    } else {
                        let tmp: Vec<u64> = tables[sa].elems[s as usize..(s + n) as usize].to_vec();
                        tables[da].elems[d as usize..(d + n) as usize].copy_from_slice(&tmp);
                    }
                }
                Op::TableGrow(t) => {
                    let tb = &mut tables[idata.tables[t as usize] as usize];
                    let n = addr!(pop!(), tb.addr64);
                    let init = pop!();
                    let fail = if tb.addr64 {
                        u64::MAX
                    } else {
                        u64::from(u32::MAX)
                    };
                    let r = grow_table(tb, n, init, &limits).unwrap_or(fail);
                    stack.push(r);
                }
                Op::TableSize(t) => {
                    let tb = &tables[idata.tables[t as usize] as usize];
                    stack.push(tb.elems.len() as u64);
                }
                Op::Drop2 => {
                    stack.pop();
                    stack.pop();
                }
                Op::Select128 => {
                    let c = pop!() as u32;
                    let b_hi = pop!();
                    let b_lo = pop!();
                    if c == 0 {
                        let n = stack.len();
                        stack[n - 2] = b_lo;
                        stack[n - 1] = b_hi;
                    }
                }
                Op::LocalGet128(i) => {
                    let at = fp + i as usize;
                    let (lo, hi) = (stack[at], stack[at + 1]);
                    stack.push(lo);
                    stack.push(hi);
                }
                Op::LocalSet128(i) => {
                    let hi = pop!();
                    let lo = pop!();
                    let at = fp + i as usize;
                    stack[at] = lo;
                    stack[at + 1] = hi;
                }
                Op::LocalTee128(i) => {
                    let n = stack.len();
                    let at = fp + i as usize;
                    stack[at] = stack[n - 2];
                    stack[at + 1] = stack[n - 1];
                }
                Op::GlobalGet128(i) => {
                    let v = globals[idata.globals[i as usize] as usize].val;
                    push128(stack, v);
                }
                Op::GlobalSet128(i) => {
                    let v = pop128(stack);
                    globals[idata.globals[i as usize] as usize].val = v;
                }
                Op::V128Const(k) => push128(stack, code.v128s[k as usize]),
                Op::Shuffle(k) => {
                    let b = pop128(stack);
                    let a = pop128(stack);
                    push128(stack, simd::shuffle(a, b, code.v128s[k as usize]));
                }
                Op::Simd(o) => simd_exec(u32::from(o), stack),
                Op::SimdLane { op, lane } => {
                    let op = u32::from(op);
                    if matches!(op, 21 | 22 | 24 | 25 | 27 | 29 | 31 | 33) {
                        let v = pop128(stack);
                        stack.push(simd::extract(op, lane, v));
                    } else {
                        let x = pop!();
                        let v = pop128(stack);
                        push128(stack, simd::replace(op, lane, v, x));
                    }
                }
                Op::SimdMem {
                    op,
                    lane,
                    offset,
                    mem,
                } => {
                    let op = u32::from(op);
                    let (_, size) = simd::mem_info(op).unwrap_or((0, 16));
                    let size = size as usize;
                    let store = op == 11 || (88..=91).contains(&op);
                    let lane_op = (84..=91).contains(&op);
                    let v = if store || lane_op { pop128(stack) } else { 0 };
                    let base = pop!();
                    let m = mem!(mem);
                    let ea = addr!(base, m.addr64).saturating_add(u64::from(offset));
                    if ea.saturating_add(size as u64) > m.len() as u64 {
                        return trap("out of bounds memory access");
                    }
                    let a = ea as usize;
                    let ok = if op == 11 {
                        m.write(a, &v.to_le_bytes())
                    } else if store {
                        let x = simd::store_lane(op, lane, v);
                        m.write(a, &x.to_le_bytes()[..size])
                    } else if op == 0 {
                        let mut buf = [0u8; 16];
                        let ok = m.read(a, &mut buf);
                        push128(stack, u128::from_le_bytes(buf));
                        ok
                    } else {
                        let mut buf = [0u8; 8];
                        let ok = m.read(a, &mut buf[..size]);
                        let raw = u64::from_le_bytes(buf);
                        push128(stack, simd::load(op, raw, v, lane));
                        ok
                    };
                    if !ok {
                        return trap("out of bounds memory access");
                    }
                }
                Op::TableFill(t) => {
                    let n = pop!();
                    let v = pop!();
                    let i = pop!();
                    let tb = &mut tables[idata.tables[t as usize] as usize];
                    let (i, n) = (addr!(i, tb.addr64), addr!(n, tb.addr64));
                    if !fits(i, n, tb.elems.len()) {
                        return trap("out of bounds table access");
                    }
                    tb.elems[i as usize..(i + n) as usize].fill(v);
                }
            }
        }
    }
}

/// Whether `off..off + n` lies within `len` (no overflow).
#[inline]
fn fits(off: u64, n: u64, len: usize) -> bool {
    off.checked_add(n).is_some_and(|e| e <= len as u64)
}

fn table_init(t: &mut TableInst, e: &ElemInst, d: u64, s: u32, n: u32) -> Result<(), WasmRtError> {
    let (s, n) = (u64::from(s), u64::from(n));
    if s + n > e.items.len() as u64 || !fits(d, n, t.elems.len()) {
        return trap("out of bounds table access");
    }
    t.elems[d as usize..(d + n) as usize].copy_from_slice(&e.items[s as usize..(s + n) as usize]);
    Ok(())
}

/// Whether two memories are the same bytes (the same instance, or two
/// instances over one Shared Data Block).
fn same_bytes(a: &MemInst, b: &MemInst) -> bool {
    match (&a.shared, &b.shared) {
        (Some(x), Some(y)) => Arc::ptr_eq(&x.0, &y.0),
        _ => core::ptr::eq(a, b),
    }
}

/// Memory `a` mutably and memory `b` (a different slot) at once.
fn pair_mut(mems: &mut [MemInst], a: usize, b: usize) -> (&mut MemInst, &MemInst) {
    if a < b {
        let (lo, hi) = mems.split_at_mut(b);
        (&mut lo[a], &hi[0])
    } else {
        let (lo, hi) = mems.split_at_mut(a);
        (&mut hi[0], &lo[b])
    }
}

fn memory_init(m: &mut MemInst, data: &[u8], d: u64, s: u32, n: u32) -> Result<(), WasmRtError> {
    let (s, n) = (u64::from(s), u64::from(n));
    if s + n > data.len() as u64 || !fits(d, n, m.len()) {
        return trap("out of bounds memory access");
    }
    if !m.write(d as usize, &data[s as usize..(s + n) as usize]) {
        return trap("out of bounds memory access");
    }
    Ok(())
}

/// Calls host function `id` with the top `ty.params.len()` slots of `stack`
/// as arguments, replacing them with its (type-checked) results.
fn call_host<M: Deref<Target = Module>>(
    id: u32,
    ty: &FuncType,
    stack: &mut Vec<u64>,
    host: StoreHost<M>,
    store: &mut Store<M>,
) -> Result<(), WasmRtError> {
    let n: usize = ty.params.iter().map(|t| t.width()).sum();
    let base = stack.len() - n;
    let args = vals_from_slots(&ty.params, &stack[base..]);
    stack.truncate(base);
    let res = host(id as usize, &args, store)?;
    if res.len() != ty.results.len() || res.iter().zip(&ty.results).any(|(v, t)| !v.fits(*t)) {
        return trap("host function returned the wrong result types");
    }
    for v in &res {
        v.push_slots(stack);
    }
    Ok(())
}

#[inline]
fn push128(stack: &mut Vec<u64>, v: u128) {
    stack.push(v as u64);
    stack.push((v >> 64) as u64);
}

#[inline]
fn pop128(stack: &mut Vec<u64>) -> u128 {
    let hi = stack.pop().unwrap_or_default();
    let lo = stack.pop().unwrap_or_default();
    u128::from(lo) | (u128::from(hi) << 64)
}

/// Runs a SIMD instruction without immediates (sub-opcode `o`) over the
/// operand stack.
fn simd_exec(o: u32, stack: &mut Vec<u64>) {
    match o {
        15..=20 => {
            let x = stack.pop().unwrap_or_default();
            push128(stack, simd::splat(o, x));
        }
        82 => {
            let c = pop128(stack);
            let b = pop128(stack);
            let a = pop128(stack);
            push128(stack, simd::bitselect(a, b, c));
        }
        83 | 99 | 100 | 131 | 132 | 163 | 164 | 195 | 196 => {
            let a = pop128(stack);
            stack.push(u64::from(simd::test(o, a)));
        }
        107..=109 | 139..=141 | 171..=173 | 203..=205 => {
            let s = stack.pop().unwrap_or_default() as u32;
            let a = pop128(stack);
            push128(stack, simd::shift(o, a, s));
        }
        simd::RELAXED_FIRST.. => {
            let n = simd::sig(o).map_or(0, |(ins, _)| ins.len());
            let c = if n == 3 { pop128(stack) } else { 0 };
            let b = if n >= 2 { pop128(stack) } else { 0 };
            let a = pop128(stack);
            push128(stack, simd::relaxed(o, a, b, c));
        }
        _ => match simd::sig(o) {
            Some((ins, _)) if ins.len() == 2 => {
                let b = pop128(stack);
                let a = pop128(stack);
                push128(stack, simd::binop(o, a, b));
            }
            _ => {
                let a = pop128(stack);
                push128(stack, simd::unop(o, a));
            }
        },
    }
}

/// Reads values of `types` laid out consecutively in `slots`.
fn vals_from_slots(types: &[ValType], slots: &[u64]) -> Vec<Val> {
    let mut at = 0;
    types
        .iter()
        .map(|t| {
            let v = Val::from_slots(&slots[at..], *t);
            at += t.width();
            v
        })
        .collect()
}
