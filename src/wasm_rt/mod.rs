//! The WebAssembly execution engine — the peer engine that *runs* `.wasm`
//! modules, distinct from [`crate::wasm`] (which *compiles* JS to WASM).
//!
//! The engine is split in five layers:
//!
//! * `decode` — a strict binary decoder (section order, LEB128 widths,
//!   UTF-8 names, reserved bytes) producing a [`Module`](crate::wasm_rt::Module);
//! * `validate` — the full WebAssembly 2.0 type checker (MVP + sign-extension,
//!   non-trapping float-to-int, multi-value, bulk memory, reference types and
//!   fixed-width SIMD) plus tail calls, extended-const and exception handling
//!   (tags, `throw`/`throw_ref`/`try_table`, and the legacy `try`/`catch`/
//!   `delegate`/`rethrow`, lowered to per-function handler regions) and
//!   threads (shared memories, atomic accesses, `memory.atomic.wait`/`notify`
//!   — blocking is the host's, through special host-call ids such as
//!   [`HOST_ATOMIC_WAIT`](crate::wasm_rt::HOST_ATOMIC_WAIT)) and multi-memory
//!   (behind `WasmLimits::multi_memory`, on by default), relaxed SIMD, typed
//!   function references and GC (recursion groups, declared subtypes,
//!   structs/arrays, casts — see `types`),
//!   which at the same time lowers each function body into a compact internal
//!   instruction array with resolved branch targets;
//! * `exec` — a [`Store`](crate::wasm_rt::Store) holding every function, table, memory, global and
//!   segment instance, shared between any number of module instances (so
//!   imports/exports link instances together exactly as the spec's store does),
//!   plus a non-recursive interpreter over the lowered code;
//! * `gc` — store lifetime: a host names the entities it still holds,
//!   [`Store::reach`](crate::wasm_rt::Store::reach) marks what they reach and
//!   [`Store::sweep`](crate::wasm_rt::Store::sweep) frees the rest (slots are
//!   reused, addresses never move);
//! * `compat` — the single-instance [`Instance`](crate::wasm_rt::Instance) façade the JS `WebAssembly`
//!   builtin is written against.
//!
//! Pure, safe `alloc`-only Rust; no foreign code. A shared memory's bytes are
//! a [`SharedBlock`](crate::cell::SharedBlock), the audited primitive behind
//! `SharedArrayBuffer`.

use alloc::string::String;
use alloc::vec::Vec;

mod compat;
mod decode;
mod exec;
mod gc;
mod num;
mod simd;
pub(crate) mod types;
mod validate;

pub use compat::{HostFunc, Instance, InstanceState};
pub use exec::{
    ATOMIC_YIELD_INTERVAL, EXCEPTION, Extern, HOST_ATOMIC_NOTIFY, HOST_ATOMIC_WAIT,
    HOST_ATOMIC_YIELD, HOST_MEMORY_FAULT, HostMemories, InstantiateError, MemHost, Run, SUSPEND,
    Store, StoreHost, Suspended, lone_agent_atomic,
};
pub use gc::{Reach, Reached, StoreStats};
pub use types::{CompType, Family, FieldType, HeapType, RefType, StorageType, SubType};

/// A decode, validation, link or execution error (a static description).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WasmRtError(pub &'static str);

/// The import dispatcher threaded through execution: given a host function's
/// id (for the [`Instance`] façade: the function-import index) and its
/// arguments, produce the results. Threading it as a parameter (rather than
/// storing a closure) lets the dispatcher borrow the host engine mutably — so a
/// JS function can be invoked for an import — without aliasing the store.
pub type ImportHost<'a> = &'a mut dyn FnMut(usize, &[Val]) -> Result<Vec<Val>, WasmRtError>;

/// One linear-memory page, in bytes (WebAssembly fixes this at 64 KiB).
pub const PAGE_SIZE: usize = 65536;

/// Feature bit: sign-extension operators (see [`Module::features`]).
pub const FEATURE_SIGN_EXT: u32 = 1;
/// Feature bit: non-trapping float-to-int conversions.
pub const FEATURE_SAT: u32 = 2;
/// Feature bit: multi-value (multiple results, block parameters).
pub const FEATURE_MULTI_VALUE: u32 = 4;
/// Feature bit: bulk memory/table operations and passive segments.
pub const FEATURE_BULK: u32 = 8;
/// Feature bit: reference types.
pub const FEATURE_REF_TYPES: u32 = 16;
/// Feature bit: extended constant expressions (`i32/i64.add/sub/mul`).
pub const FEATURE_EXTENDED_CONST: u32 = 32;
/// Feature bit: tail calls (`return_call`, `return_call_indirect`).
pub const FEATURE_TAIL_CALL: u32 = 64;
/// Feature bit: fixed-width SIMD (`v128`).
pub const FEATURE_SIMD: u32 = 128;
/// Feature bit: exception handling (tags, `throw`, `throw_ref`, `try_table`,
/// and the legacy `try`/`catch`/`catch_all`/`delegate`/`rethrow`).
pub const FEATURE_EXCEPTIONS: u32 = 256;
/// Feature bit: threads (shared memories, atomic memory accesses,
/// `memory.atomic.wait`/`notify`, `atomic.fence`).
pub const FEATURE_THREADS: u32 = 512;
/// Feature bit: multi-memory (several memories, memory indices on memory
/// instructions).
pub const FEATURE_MULTI_MEMORY: u32 = 1024;

/// Feature bit: relaxed SIMD (the `0xfd 0x100..=0x113` instructions, each
/// with one fixed, deterministic choice among its allowed results).
pub const FEATURE_RELAXED_SIMD: u32 = 2048;

/// Feature bit: typed function references (`call_ref`, `ref.as_non_null`,
/// `br_on_null`/`br_on_non_null`, non-null and concrete reference types).
pub const FEATURE_FUNC_REFS: u32 = 4096;
/// Feature bit: garbage collection (structs, arrays, `i31`, casts,
/// recursive types and declared subtyping).
pub const FEATURE_GC: u32 = 8192;
/// Feature bit: memory64 (memories and tables with `i64` addresses).
pub const FEATURE_MEMORY64: u32 = 16384;

/// The bit pattern of a null reference in the engine's untyped value slots.
pub(crate) const NULL_REF: u64 = u64::MAX;

/// A WebAssembly value: the numeric core, `v128`, and references (one
/// variant per reference hierarchy).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Val {
    /// 32-bit integer (sign-agnostic; ops pick the interpretation).
    I32(i32),
    /// 64-bit integer.
    I64(i64),
    /// 32-bit float.
    F32(f32),
    /// 64-bit float.
    F64(f64),
    /// A `funcref`: `Some(function address)` or `None` for `ref.null func`.
    /// For a single-module [`Instance`] the address is the module's function
    /// index; in a shared [`Store`] it is the store-wide function address.
    FuncRef(Option<u32>),
    /// An `externref`: `Some(host_id)` (an opaque token the host maps to a JS
    /// value) or `None` for `ref.null extern`. An internal reference
    /// converted with `extern.convert_any` keeps its `anyref` bits.
    ExternRef(Option<u64>),
    /// An `exnref`: `Some(exception address)` in the store, or `None` for
    /// `ref.null exn`.
    ExnRef(Option<u32>),
    /// An internal reference (`anyref` and below): `Some(bits)` — an `i31`,
    /// a struct or array in the store, or a host reference converted with
    /// `any.convert_extern` (see [`anyref`]) — or `None` for null.
    AnyRef(Option<u64>),
    /// A 128-bit vector (lane 0 in the least significant bits).
    V128(u128),
}

/// The encoding of internal (`anyref`) references in a value slot: a tag in
/// the top bits, so the kind of a reference is known from its bits alone.
pub mod anyref {
    /// Tag of an `i31`: the low 31 bits are the value.
    pub const I31: u64 = 0x4000_0000_0000_0000;
    /// Tag of a struct or array: the low 32 bits are its store address.
    pub const OBJ: u64 = 0x2000_0000_0000_0000;
    /// Tag of an external reference internalized by `any.convert_extern`:
    /// the low bits are the `externref` token.
    pub const HOST: u64 = 0x1000_0000_0000_0000;
    /// The tag bits.
    pub const TAG: u64 = 0x7000_0000_0000_0000;

    /// `ref.i31`: the low 31 bits of `v`.
    #[must_use]
    pub fn i31(v: u32) -> u64 {
        I31 | u64::from(v & 0x7fff_ffff)
    }

    /// `any.convert_extern` of a non-null `externref` token.
    #[must_use]
    pub fn internalize(token: u64) -> u64 {
        if token & TAG == I31 || token & TAG == OBJ {
            token
        } else {
            HOST | token
        }
    }

    /// `extern.convert_any` of a non-null `anyref`.
    #[must_use]
    pub fn externalize(bits: u64) -> u64 {
        if bits & TAG == HOST {
            bits & !TAG
        } else {
            bits
        }
    }
}

impl Val {
    /// The value type of this runtime value (for a reference: its
    /// hierarchy's nullable top type).
    #[must_use]
    pub fn val_type(self) -> ValType {
        match self {
            Val::I32(_) => ValType::I32,
            Val::I64(_) => ValType::I64,
            Val::F32(_) => ValType::F32,
            Val::F64(_) => ValType::F64,
            Val::FuncRef(_) => ValType::FUNCREF,
            Val::ExternRef(_) => ValType::EXTERNREF,
            Val::ExnRef(_) => ValType::EXNREF,
            Val::AnyRef(_) => ValType::ANYREF,
            Val::V128(_) => ValType::V128,
        }
    }

    /// Whether this value is a reference.
    #[must_use]
    pub fn is_ref(self) -> bool {
        matches!(
            self,
            Val::FuncRef(_) | Val::ExternRef(_) | Val::ExnRef(_) | Val::AnyRef(_)
        )
    }

    /// Whether this is a null reference.
    #[must_use]
    pub fn is_null(self) -> bool {
        matches!(
            self,
            Val::FuncRef(None) | Val::ExternRef(None) | Val::ExnRef(None) | Val::AnyRef(None)
        )
    }

    /// Whether this value can be stored where type `t` is expected, judged
    /// by kind: the same numeric type, or a reference of `t`'s hierarchy
    /// (null only when `t` is nullable). Concrete defined types are the
    /// store's to check.
    #[must_use]
    pub fn fits(self, t: ValType) -> bool {
        match (self, t) {
            (v, ValType::Ref(rt)) => {
                let fam = match v {
                    Val::FuncRef(_) => Family::Func,
                    Val::ExternRef(_) => Family::Extern,
                    Val::ExnRef(_) => Family::Exn,
                    Val::AnyRef(_) => Family::Any,
                    _ => return false,
                };
                fam == rt.heap.family() && (rt.nullable || !v.is_null())
            }
            (v, t) => v.val_type() == t,
        }
    }

    /// The zero / null value of type `t` (a fresh local, a new table slot).
    #[must_use]
    pub fn default_of(t: ValType) -> Val {
        match t {
            ValType::I32 => Val::I32(0),
            ValType::I64 => Val::I64(0),
            ValType::F32 => Val::F32(0.0),
            ValType::F64 => Val::F64(0.0),
            ValType::V128 => Val::V128(0),
            ValType::Ref(rt) => match rt.heap.family() {
                Family::Func => Val::FuncRef(None),
                Family::Extern => Val::ExternRef(None),
                Family::Exn => Val::ExnRef(None),
                Family::Any => Val::AnyRef(None),
            },
        }
    }

    /// Pushes this value's untyped slot(s) — one, or two for a `v128` (low
    /// half first) — onto an interpreter stack.
    pub(crate) fn push_slots(self, out: &mut Vec<u64>) {
        match self {
            Val::V128(v) => {
                out.push(v as u64);
                out.push((v >> 64) as u64);
            }
            v => out.push(v.to_slot()),
        }
    }

    /// Reads a value of type `t` from the start of `s` (its
    /// [`width`](ValType::width) slots).
    pub(crate) fn from_slots(s: &[u64], t: ValType) -> Val {
        match t {
            ValType::V128 => Val::V128(
                u128::from(s.first().copied().unwrap_or(0))
                    | (u128::from(s.get(1).copied().unwrap_or(0)) << 64),
            ),
            t => Val::from_slot(s.first().copied().unwrap_or(0), t),
        }
    }

    /// This value as one 128-bit cell (how globals store any type).
    pub(crate) fn to_wide(self) -> u128 {
        match self {
            Val::V128(v) => v,
            v => u128::from(v.to_slot()),
        }
    }

    /// Reinterprets a 128-bit cell as a value of type `t`.
    pub(crate) fn from_wide(w: u128, t: ValType) -> Val {
        match t {
            ValType::V128 => Val::V128(w),
            t => Val::from_slot(w as u64, t),
        }
    }

    /// This value as an untyped 64-bit slot (the interpreter's representation;
    /// a `v128` keeps only its low half — see [`push_slots`](Self::push_slots)).
    pub(crate) fn to_slot(self) -> u64 {
        match self {
            Val::I32(v) => u64::from(v as u32),
            Val::I64(v) => v as u64,
            Val::F32(v) => u64::from(v.to_bits()),
            Val::F64(v) => v.to_bits(),
            Val::FuncRef(f) => f.map_or(NULL_REF, u64::from),
            Val::ExternRef(e) | Val::AnyRef(e) => e.unwrap_or(NULL_REF),
            Val::ExnRef(e) => e.map_or(NULL_REF, u64::from),
            Val::V128(v) => v as u64,
        }
    }

    /// Reinterprets an untyped slot as a value of type `t`.
    pub(crate) fn from_slot(s: u64, t: ValType) -> Val {
        let opt = |s: u64| if s == NULL_REF { None } else { Some(s) };
        match t {
            ValType::I32 => Val::I32(s as u32 as i32),
            ValType::I64 => Val::I64(s as i64),
            ValType::F32 => Val::F32(f32::from_bits(s as u32)),
            ValType::F64 => Val::F64(f64::from_bits(s)),
            ValType::V128 => Val::V128(u128::from(s)),
            ValType::Ref(rt) => match rt.heap.family() {
                Family::Func => Val::FuncRef(opt(s).map(|s| s as u32)),
                Family::Extern => Val::ExternRef(opt(s)),
                Family::Exn => Val::ExnRef(opt(s).map(|s| s as u32)),
                Family::Any => Val::AnyRef(opt(s)),
            },
        }
    }

    /// Marshals this WASM value to a JS value (a `NanBox` number) — the result
    /// side of the JS↔WASM boundary.
    #[must_use]
    pub fn to_nanbox(self) -> crate::nanbox::NanBox {
        match self {
            Val::I32(v) => crate::nanbox::NanBox::number(f64::from(v)),
            Val::I64(v) => crate::nanbox::NanBox::number(v as f64),
            Val::F32(v) => crate::nanbox::NanBox::number(f64::from(v)),
            Val::F64(v) => crate::nanbox::NanBox::number(v),
            // Reference values have no numeric image; the JS boundary marshals
            // them via the host-id side table, so a bare `to_nanbox` maps every
            // reference (null or not) to `null` as a safe fallback.
            Val::FuncRef(_) | Val::ExternRef(_) | Val::ExnRef(_) | Val::AnyRef(_) => {
                crate::nanbox::NanBox::null()
            }
            // A `v128` never crosses the JS boundary (the JS API throws).
            Val::V128(_) => crate::nanbox::NanBox::undefined(),
        }
    }

    /// Marshals a JS value (`NanBox`) into a WASM value of type `ty` — the
    /// argument side of the boundary. Numbers and booleans convert; a JS `null`
    /// maps to a null reference for the reference types; other combinations are
    /// rejected (the host bridge handles non-null references via its side table).
    #[must_use]
    pub fn from_nanbox(v: crate::nanbox::NanBox, ty: ValType) -> Option<Val> {
        use crate::nanbox::Unpacked;
        if ty == ValType::V128 {
            return None;
        }
        if ty.is_ref() {
            return match v.unpack() {
                Unpacked::Null => Some(Val::default_of(ty)),
                _ => None,
            };
        }
        let n = match v.unpack() {
            Unpacked::Number(n) => n,
            Unpacked::Bool(b) => f64::from(u8::from(b)),
            _ => return None,
        };
        Some(match ty {
            ValType::I32 => Val::I32(num::js_to_int32(n)),
            ValType::I64 => Val::I64(n as i64),
            ValType::F32 => Val::F32(n as f32),
            ValType::F64 => Val::F64(n),
            ValType::Ref(_) | ValType::V128 => return None,
        })
    }
}

/// A value type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ValType {
    /// `i32`
    I32,
    /// `i64`
    I64,
    /// `f32`
    F32,
    /// `f64`
    F64,
    /// `v128` (a 128-bit SIMD vector)
    V128,
    /// A reference type.
    Ref(RefType),
}

impl ValType {
    /// `funcref` (`(ref null func)`).
    pub const FUNCREF: ValType = ValType::Ref(RefType::null(HeapType::Func));
    /// `externref` (`(ref null extern)`).
    pub const EXTERNREF: ValType = ValType::Ref(RefType::null(HeapType::Extern));
    /// `exnref` (`(ref null exn)`).
    pub const EXNREF: ValType = ValType::Ref(RefType::null(HeapType::Exn));
    /// `anyref` (`(ref null any)`).
    pub const ANYREF: ValType = ValType::Ref(RefType::null(HeapType::Any));

    /// Whether this is a reference type.
    #[must_use]
    pub fn is_ref(self) -> bool {
        matches!(self, ValType::Ref(_))
    }

    /// The reference type, if this is one.
    #[must_use]
    pub fn as_ref_type(self) -> Option<RefType> {
        match self {
            ValType::Ref(rt) => Some(rt),
            _ => None,
        }
    }

    /// Whether this is a numeric type.
    #[must_use]
    pub fn is_num(self) -> bool {
        !self.is_ref() && self != ValType::V128
    }

    /// Whether a local of this type has a default value (everything but a
    /// non-null reference).
    #[must_use]
    pub fn defaultable(self) -> bool {
        !matches!(
            self,
            ValType::Ref(RefType {
                nullable: false,
                ..
            })
        )
    }

    /// The number of 64-bit interpreter slots a value of this type occupies.
    #[must_use]
    pub fn width(self) -> usize {
        if self == ValType::V128 { 2 } else { 1 }
    }

    /// This type with every defined heap type's index replaced by `f(index)`.
    #[must_use]
    pub fn map_def(self, f: impl FnOnce(u32) -> u32) -> ValType {
        match self {
            ValType::Ref(rt) => ValType::Ref(RefType {
                nullable: rt.nullable,
                heap: rt.heap.map_def(f),
            }),
            t => t,
        }
    }

    /// Whether `self <: other` (numeric types only match themselves;
    /// `def_sub` decides between two defined types).
    pub fn sub_of(self, other: ValType, def_sub: &dyn Fn(u32, u32) -> bool) -> bool {
        match (self, other) {
            (ValType::Ref(a), ValType::Ref(b)) => a.sub_of(b, def_sub),
            (a, b) => a == b,
        }
    }
}

/// The type of an import or export (type reflection).
#[derive(Debug, Clone)]
pub enum ExternType<'a> {
    /// A function of this type.
    Func(&'a FuncType),
    /// A table.
    Table(TableType),
    /// A linear memory.
    Memory(MemType),
    /// A global.
    Global(GlobalType),
    /// A tag whose parameters are this type's.
    Tag(&'a FuncType),
}

/// The empty function type `[] -> []`.
static EMPTY_FUNC_TYPE: FuncType = FuncType {
    params: Vec::new(),
    results: Vec::new(),
};

/// A function type `(params) -> (results)`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct FuncType {
    /// Parameter types.
    pub params: Vec<ValType>,
    /// Result types.
    pub results: Vec<ValType>,
}

/// A table type: element reference type + limits (min elements, optional max).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableType {
    /// The table's element type (`funcref` or `externref`).
    pub elem: ValType,
    /// Minimum size, in elements.
    pub min: u64,
    /// Maximum size in elements, if the limits declared one.
    pub max: Option<u64>,
    /// Indexed by `i64` (memory64's table64) rather than `i32`.
    pub addr64: bool,
}

impl TableType {
    /// The table's address type (`i32`, or `i64` for a table64).
    #[must_use]
    pub fn addr_type(&self) -> ValType {
        if self.addr64 {
            ValType::I64
        } else {
            ValType::I32
        }
    }
}

/// A memory type: limits in 64 KiB pages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemType {
    /// Minimum size, in pages.
    pub min: u64,
    /// Maximum size in pages, if declared.
    pub max: Option<u64>,
    /// A shared memory (threads proposal): its bytes may be accessed by
    /// several agents at once, it never moves or detaches, and it must
    /// declare a maximum.
    pub shared: bool,
    /// Addressed by `i64` (memory64) rather than `i32`.
    pub addr64: bool,
}

impl MemType {
    /// The memory's address type (`i32`, or `i64` for a memory64).
    #[must_use]
    pub fn addr_type(&self) -> ValType {
        if self.addr64 {
            ValType::I64
        } else {
            ValType::I32
        }
    }
}

/// A global type: value type + mutability.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GlobalType {
    /// The global's value type.
    pub ty: ValType,
    /// Whether `global.set` may write it.
    pub mutable: bool,
}

/// What an import expects to be supplied with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportDesc {
    /// A function of the given type index.
    Func(u32),
    /// A table.
    Table(TableType),
    /// A linear memory.
    Memory(MemType),
    /// A global.
    Global(GlobalType),
    /// A tag (exception handling) of the given type index.
    Tag(u32),
}

/// A module import: `(module name, field name, descriptor)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Import {
    /// The module namespace (`importObject[module]`).
    pub module: String,
    /// The field name (`importObject[module][name]`).
    pub name: String,
    /// What is imported.
    pub desc: ImportDesc,
}

/// The kind of an export (also the external-kind byte of the binary format).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExternKind {
    /// A function.
    Func = 0,
    /// A table.
    Table = 1,
    /// A memory.
    Memory = 2,
    /// A global.
    Global = 3,
    /// A tag.
    Tag = 4,
}

/// A module export.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Export {
    /// The export name.
    pub name: String,
    /// What kind of entity is exported.
    pub kind: ExternKind,
    /// The index of the entity in its module index space.
    pub index: u32,
}

/// One instruction of a constant expression (global initializers, segment
/// offsets and element items).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum ConstOp {
    /// A numeric constant (`i32/i64/f32/f64/v128.const`) as its type + bits.
    Const(ValType, u128),
    /// `ref.null t`.
    RefNull(ValType),
    /// `ref.func x`.
    RefFunc(u32),
    /// `global.get x`.
    GlobalGet(u32),
    /// Extended-constant arithmetic (`i32/i64.add/sub/mul`), keyed by opcode.
    Arith(u8),
    /// GC: `struct.new[_default] $t`.
    StructNew(u32),
    StructNewDefault(u32),
    /// GC: `array.new[_default] $t`, `array.new_fixed $t n`.
    ArrayNew(u32),
    ArrayNewDefault(u32),
    ArrayNewFixed(u32, u32),
    /// GC: `ref.i31`, `any.convert_extern`, `extern.convert_any`.
    RefI31,
    AnyConvertExtern,
    ExternConvertAny,
}

/// A constant expression: a short straight-line instruction sequence.
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct ConstExpr(pub(crate) Vec<ConstOp>);

/// How an element segment is applied.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ElemMode {
    /// Copied into `table` at `offset` during instantiation, then dropped.
    Active { table: u32, offset: ConstExpr },
    /// Kept for an explicit `table.init`.
    Passive,
    /// Only declares functions as reference-able; dropped at instantiation.
    Declarative,
}

/// A decoded element segment.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ElemSegment {
    pub(crate) mode: ElemMode,
    pub(crate) ty: ValType,
    pub(crate) items: Vec<ConstExpr>,
}

/// How a data segment is applied.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum DataMode {
    /// Copied into `mem` at `offset` during instantiation, then dropped.
    Active { mem: u32, offset: ConstExpr },
    /// Kept for an explicit `memory.init`.
    Passive,
}

/// A decoded data segment.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct DataSegment {
    pub(crate) mode: DataMode,
    pub(crate) bytes: Vec<u8>,
}

/// A branch target resolved at validation time: jump to `pc`, keeping the top
/// `keep` operands and dropping everything above frame slot `height`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct BrTarget {
    pub(crate) pc: u32,
    pub(crate) height: u32,
    pub(crate) keep: u32,
}

/// A memory access: the access kind (see `exec`) and the static offset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MemArg {
    pub(crate) op: u8,
    pub(crate) offset: u32,
    /// The memory index (multi-memory; `0` otherwise).
    pub(crate) mem: u32,
}

/// The lowered instruction set the interpreter executes. Structured control
/// flow is gone: `block`/`loop` vanish, `if`/`else` become conditional and
/// unconditional jumps, and every branch carries its resolved [`BrTarget`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Op {
    Unreachable,
    Br(BrTarget),
    BrIf(BrTarget),
    /// `br_table`: `len` targets at `start` in the function's target table
    /// (the last one is the default).
    BrTable {
        start: u32,
        len: u32,
    },
    /// Pop an `i32`; if it is zero, jump to the `pc`.
    IfFalse(u32),
    Jump(u32),
    Return,
    Call(u32),
    CallIndirect {
        ty: u32,
        table: u32,
    },
    /// `return_call`: a call that replaces the current frame.
    ReturnCall(u32),
    /// `return_call_indirect`.
    ReturnCallIndirect {
        ty: u32,
        table: u32,
    },
    Drop,
    Select,
    LocalGet(u32),
    LocalSet(u32),
    LocalTee(u32),
    GlobalGet(u32),
    GlobalSet(u32),
    TableGet(u32),
    TableSet(u32),
    Load(MemArg),
    Store(MemArg),
    /// A memory access whose static offset exceeds 4 GiB (a memory64's):
    /// always out of bounds, since a memory never exceeds 4 GiB at run
    /// time — it traps.
    MemOob,
    /// `memory.size`/`memory.grow` of the given memory index.
    MemorySize(u32),
    MemoryGrow(u32),
    Const(u64),
    /// A numeric instruction, by its single-byte opcode (`0x45..=0xc4`).
    Num(u8),
    /// A saturating truncation (`0xfc 0..=7`).
    TruncSat(u8),
    RefNull,
    RefIsNull,
    RefFunc(u32),
    MemoryInit {
        data: u32,
        mem: u32,
    },
    DataDrop(u32),
    MemoryCopy {
        dst: u32,
        src: u32,
    },
    MemoryFill(u32),
    TableInit {
        table: u32,
        elem: u32,
    },
    ElemDrop(u32),
    /// `throw x`: a new exception of tag `x` with the tag's parameters.
    Throw(u32),
    /// `throw_ref`: rethrows the popped `exnref` (traps on null).
    ThrowRef,
    /// Legacy `rethrow`: rethrows the exception a `catch` body holds in the
    /// given (frame-relative) slot.
    Rethrow(u32),
    TableCopy {
        dst: u32,
        src: u32,
    },
    TableGrow(u32),
    TableSize(u32),
    TableFill(u32),
    /// `drop` of a `v128` (two slots).
    Drop2,
    /// `select` over `v128` operands.
    Select128,
    /// `local.get/set/tee` of a `v128` local at the given *slot* offset.
    LocalGet128(u32),
    LocalSet128(u32),
    LocalTee128(u32),
    /// `global.get/set` of a `v128` global.
    GlobalGet128(u32),
    GlobalSet128(u32),
    /// `v128.const`: an index into the function's `v128s` pool.
    V128Const(u32),
    /// `i8x16.shuffle`: the lane mask's index into the `v128s` pool.
    Shuffle(u32),
    /// A SIMD instruction without immediates, by its `0xfd` sub-opcode.
    Simd(u16),
    /// A lane extract/replace: sub-opcode and lane index.
    SimdLane {
        op: u8,
        lane: u8,
    },
    /// A SIMD load/store (lane forms carry their lane index).
    SimdMem {
        op: u8,
        lane: u8,
        offset: u32,
        mem: u32,
    },
    /// A threads-proposal atomic memory access, by its `0xfe` sub-opcode
    /// (`atomic.fence` lowers to nothing).
    Atomic(MemArg),
    /// `call_ref $t` (type index; traps on null).
    CallRef(u32),
    /// `return_call_ref $t`.
    ReturnCallRef(u32),
    /// `ref.as_non_null`: traps on null.
    RefAsNonNull,
    /// `br_on_null`: branch (dropping the null) when the top is null.
    BrOnNull(BrTarget),
    /// `br_on_non_null`: branch (keeping the reference) when it is not.
    BrOnNonNull(BrTarget),
    /// `struct.new $t` / `struct.new_default $t` (type index).
    StructNew(u32),
    StructNewDefault(u32),
    /// `struct.get[_s|_u] $t $f` (`signed` for `_s`).
    StructGet {
        ty: u32,
        field: u32,
        signed: bool,
    },
    StructSet {
        ty: u32,
        field: u32,
    },
    ArrayNew(u32),
    ArrayNewDefault(u32),
    ArrayNewFixed {
        ty: u32,
        n: u32,
    },
    ArrayNewData {
        ty: u32,
        seg: u32,
    },
    ArrayNewElem {
        ty: u32,
        seg: u32,
    },
    ArrayGet {
        ty: u32,
        signed: bool,
    },
    ArraySet(u32),
    ArrayLen,
    ArrayFill(u32),
    ArrayCopy {
        dst: u32,
        src: u32,
    },
    ArrayInitData {
        ty: u32,
        seg: u32,
    },
    ArrayInitElem {
        ty: u32,
        seg: u32,
    },
    /// `ref.test rt` / `ref.cast rt` (a defined heap type by type index).
    RefTest(RefType),
    RefCast(RefType),
    /// `br_on_cast` / `br_on_cast_fail`: an index into the function's
    /// [`CastBr`] table.
    BrOnCast(u32),
    AnyConvertExtern,
    ExternConvertAny,
    RefI31,
    /// `i31.get_s` (`true`) / `i31.get_u`.
    I31Get(bool),
    RefEq,
}

/// A `br_on_cast`/`br_on_cast_fail`: where it branches, the type cast to,
/// and whether it branches on failure.
#[derive(Debug, Clone, Copy)]
pub(crate) struct CastBr {
    pub(crate) target: BrTarget,
    pub(crate) ty: RefType,
    pub(crate) on_fail: bool,
}

/// A validated, lowered function body.
#[derive(Debug, Clone, Default)]
pub(crate) struct Code {
    /// The initial slots of the declared locals beyond the parameters (a
    /// `v128` local takes two).
    pub(crate) local_init: Vec<u64>,
    /// Parameter slots (a `v128` counts two).
    pub(crate) n_params: u32,
    /// Result slots (a `v128` counts two).
    pub(crate) n_results: u32,
    /// The `v128` constants and shuffle masks referenced by the code.
    pub(crate) v128s: Vec<u128>,
    /// The lowered instructions.
    pub(crate) ops: Vec<Op>,
    /// `br_table` target lists, referenced by [`Op::BrTable`].
    pub(crate) targets: Vec<BrTarget>,
    /// Exception-handler regions (`try_table` and legacy `try` bodies), in
    /// the order their bodies start (so an inner region follows its outer
    /// one).
    pub(crate) regions: Vec<Region>,
    /// `br_on_cast`/`br_on_cast_fail` targets, referenced by [`Op::BrOnCast`].
    pub(crate) casts: Vec<CastBr>,
}

/// The ops of a `try_table` / legacy `try` body and what catches there.
#[derive(Debug, Clone, Default)]
pub(crate) struct Region {
    /// The body's op range `start..end`.
    pub(crate) start: u32,
    pub(crate) end: u32,
    /// The region searched next when no handler here matches: the enclosing
    /// region, or a `delegate`'s target; `None` leaves the function.
    pub(crate) next: Option<u32>,
    /// The handlers, tried in order.
    pub(crate) handlers: Vec<Handler>,
}

/// One `catch` clause.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Handler {
    /// The tag index caught, or `None` for `catch_all`.
    pub(crate) tag: Option<u32>,
    /// Where control goes: the stack is cut to `target.height`, then the
    /// handler's values are pushed and execution continues at `target.pc`.
    pub(crate) target: BrTarget,
    /// What is pushed: a legacy `catch` pushes the exception (its hidden
    /// slot, for `rethrow`) then the payload; a `try_table` clause pushes the
    /// payload, then the exception if it is a `_ref` clause.
    pub(crate) legacy: bool,
    pub(crate) push_ref: bool,
}

/// A decoded and validated WebAssembly module, ready to instantiate.
#[derive(Debug, Default, Clone)]
pub struct Module {
    /// The function type of every type index (a default, empty one for a
    /// struct or array type; see `defs`).
    pub(crate) types: Vec<FuncType>,
    /// Every type definition (function references / GC), by type index.
    pub(crate) defs: Vec<types::SubType>,
    /// The recursion group of each type: `(first index, length)`.
    pub(crate) rec_group: Vec<(u32, u32)>,
    /// Each type's equivalence class within the module: two indices denote
    /// the same type (iso-recursively) exactly when their classes are
    /// equal. Filled by validation.
    pub(crate) type_class: Vec<u32>,
    /// The initializer of each module-defined table (`None`: null).
    pub(crate) table_inits: Vec<Option<ConstExpr>>,
    pub(crate) imports: Vec<Import>,
    /// Type index of every function (imports first).
    pub(crate) funcs: Vec<u32>,
    pub(crate) n_func_imports: usize,
    /// Every table (imports first).
    pub(crate) tables: Vec<TableType>,
    pub(crate) n_table_imports: usize,
    /// Every memory (imports first).
    pub(crate) mems: Vec<MemType>,
    pub(crate) n_mem_imports: usize,
    /// Every global's type (imports first).
    pub(crate) globals: Vec<GlobalType>,
    pub(crate) n_global_imports: usize,
    /// The type index of every tag (imports first).
    pub(crate) tags: Vec<u32>,
    pub(crate) n_tag_imports: usize,
    /// Initializers of the module-defined globals.
    pub(crate) global_inits: Vec<ConstExpr>,
    pub(crate) exports: Vec<Export>,
    pub(crate) start: Option<u32>,
    pub(crate) elems: Vec<ElemSegment>,
    pub(crate) datas: Vec<DataSegment>,
    pub(crate) data_count: Option<u32>,
    /// Lowered bodies of the module-defined functions.
    pub(crate) code: Vec<Code>,
    /// Post-MVP features the module uses (`FEATURE_*` bits).
    pub(crate) features: u32,
    /// Custom sections, in order: `(name, contents)`.
    pub(crate) customs: Vec<(String, Vec<u8>)>,
    /// Resource limits in force for this module: the decode-time caps applied
    /// while decoding, and the run-time call-depth/fuel budget.
    pub(crate) limits: crate::limits::WasmLimits,
}

impl Module {
    /// Decodes and validates a WebAssembly binary module with the default
    /// [`WasmLimits`](crate::limits::WasmLimits).
    ///
    /// # Errors
    /// Returns `WasmRtError` on a malformed or invalid module.
    pub fn decode(bytes: &[u8]) -> Result<Module, WasmRtError> {
        Self::decode_with_limits(bytes, &crate::limits::WasmLimits::default())
    }

    /// Decodes and validates a WebAssembly binary module, enforcing `limits` on
    /// the decode-time caps (memory pages, table elements, locals per function)
    /// and recording them so execution uses the same call-depth/fuel budget.
    ///
    /// # Errors
    /// Returns `WasmRtError` on a malformed or invalid module, or a declared
    /// size that exceeds the supplied limits.
    pub fn decode_with_limits(
        bytes: &[u8],
        limits: &crate::limits::WasmLimits,
    ) -> Result<Module, WasmRtError> {
        let (mut m, bodies) = decode::decode(bytes, limits)?;
        validate::validate_module(&mut m, &bodies)?;
        Ok(m)
    }

    /// The post-MVP features this module uses, as `FEATURE_*` bits.
    #[must_use]
    pub fn features(&self) -> u32 {
        self.features
    }

    /// The resource limits this module was decoded with.
    #[must_use]
    pub fn limits(&self) -> &crate::limits::WasmLimits {
        &self.limits
    }

    /// The type of function `index` (imports + defined), or `None`.
    #[must_use]
    pub fn func_type(&self, index: u32) -> Option<&FuncType> {
        self.funcs
            .get(index as usize)
            .and_then(|t| self.types.get(*t as usize))
    }

    /// The type section: every function type, by type index.
    #[must_use]
    pub fn types(&self) -> &[FuncType] {
        &self.types
    }

    /// Every import, in declaration order.
    #[must_use]
    pub fn imports(&self) -> &[Import] {
        &self.imports
    }

    /// Every export, in declaration order.
    #[must_use]
    pub fn exports(&self) -> &[Export] {
        &self.exports
    }

    /// `(module, field)` of each *function* import, in declaration order (the
    /// order host functions are bound in).
    #[must_use]
    pub fn import_names(&self) -> Vec<(&str, &str)> {
        self.imports
            .iter()
            .filter(|i| matches!(i.desc, ImportDesc::Func(_)))
            .map(|i| (i.module.as_str(), i.name.as_str()))
            .collect()
    }

    /// `(module, field, type)` of each *global* import, in declaration order.
    #[must_use]
    pub fn global_import_names(&self) -> Vec<(&str, &str, ValType)> {
        self.imports
            .iter()
            .filter_map(|i| match i.desc {
                ImportDesc::Global(g) => Some((i.module.as_str(), i.name.as_str(), g.ty)),
                _ => None,
            })
            .collect()
    }

    fn exports_of(&self, kind: ExternKind) -> Vec<(&str, u32)> {
        self.exports
            .iter()
            .filter(|e| e.kind == kind)
            .map(|e| (e.name.as_str(), e.index))
            .collect()
    }

    /// The names of all exported functions, in declaration order.
    #[must_use]
    pub fn export_names(&self) -> Vec<&str> {
        self.exports_of(ExternKind::Func)
            .into_iter()
            .map(|(n, _)| n)
            .collect()
    }

    /// The `(name, global index)` of each exported global.
    #[must_use]
    pub fn global_exports(&self) -> Vec<(&str, u32)> {
        self.exports_of(ExternKind::Global)
    }

    /// `(name, memory index)` of each exported memory.
    #[must_use]
    pub fn memory_exports(&self) -> Vec<(&str, u32)> {
        self.exports_of(ExternKind::Memory)
    }

    /// `(name, table index)` of each exported table.
    #[must_use]
    pub fn table_exports(&self) -> Vec<(&str, u32)> {
        self.exports_of(ExternKind::Table)
    }

    /// The element reference type of table `index` (imports + defined).
    #[must_use]
    pub fn table_type(&self, index: u32) -> Option<ValType> {
        self.tables.get(index as usize).map(|t| t.elem)
    }

    /// Whether global `index` (imports + defined) is declared mutable.
    #[must_use]
    pub fn global_is_mutable(&self, index: u32) -> bool {
        self.globals.get(index as usize).is_some_and(|g| g.mutable)
    }

    /// Every export's `(name, kind)` (kind: 0=function, 1=table, 2=memory,
    /// 3=global) — backing `WebAssembly.Module.exports`.
    #[must_use]
    pub fn export_descriptors(&self) -> Vec<(&str, u8)> {
        self.exports
            .iter()
            .map(|e| (e.name.as_str(), e.kind as u8))
            .collect()
    }

    /// Every import's `(module, field, kind)` — `WebAssembly.Module.imports`.
    #[must_use]
    pub fn import_descriptors(&self) -> Vec<(&str, &str, u8)> {
        self.imports
            .iter()
            .map(|i| {
                let k = match i.desc {
                    ImportDesc::Func(_) => 0,
                    ImportDesc::Table(_) => 1,
                    ImportDesc::Memory(_) => 2,
                    ImportDesc::Global(_) => 3,
                    ImportDesc::Tag(_) => 4,
                };
                (i.module.as_str(), i.name.as_str(), k)
            })
            .collect()
    }

    /// The type of every export, in declaration order (type reflection's
    /// `Module.exports(m)[i].type`). Concrete types keep module indices.
    #[must_use]
    pub fn export_types(&self) -> Vec<ExternType<'_>> {
        let func = |t: Option<&u32>| t.and_then(|t| self.types.get(*t as usize));
        self.exports
            .iter()
            .map(|e| {
                let i = e.index as usize;
                match e.kind {
                    ExternKind::Func => {
                        ExternType::Func(func(self.funcs.get(i)).unwrap_or(&EMPTY_FUNC_TYPE))
                    }
                    ExternKind::Table => {
                        ExternType::Table(self.tables.get(i).cloned().unwrap_or(TableType {
                            elem: ValType::FUNCREF,
                            min: 0,
                            max: None,
                            addr64: false,
                        }))
                    }
                    ExternKind::Memory => {
                        ExternType::Memory(self.mems.get(i).copied().unwrap_or(MemType {
                            min: 0,
                            max: None,
                            shared: false,
                            addr64: false,
                        }))
                    }
                    ExternKind::Global => {
                        ExternType::Global(self.globals.get(i).copied().unwrap_or(GlobalType {
                            ty: ValType::I32,
                            mutable: false,
                        }))
                    }
                    ExternKind::Tag => {
                        ExternType::Tag(func(self.tags.get(i)).unwrap_or(&EMPTY_FUNC_TYPE))
                    }
                }
            })
            .collect()
    }

    /// The type of every import, in declaration order (type reflection's
    /// `Module.imports(m)[i].type`). Concrete types keep module indices.
    #[must_use]
    pub fn import_types(&self) -> Vec<ExternType<'_>> {
        let func = |t: u32| self.types.get(t as usize).unwrap_or(&EMPTY_FUNC_TYPE);
        self.imports
            .iter()
            .map(|i| match &i.desc {
                ImportDesc::Func(t) => ExternType::Func(func(*t)),
                ImportDesc::Table(t) => ExternType::Table(t.clone()),
                ImportDesc::Memory(m) => ExternType::Memory(*m),
                ImportDesc::Global(g) => ExternType::Global(*g),
                ImportDesc::Tag(t) => ExternType::Tag(func(*t)),
            })
            .collect()
    }

    /// The index of an exported *function*, or `None`.
    #[must_use]
    pub fn export(&self, name: &str) -> Option<u32> {
        self.exports
            .iter()
            .find(|e| e.name == name && e.kind == ExternKind::Func)
            .map(|e| e.index)
    }

    /// The contents of every custom section named `name`, in module order.
    pub fn custom_sections<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a [u8]> + 'a {
        self.customs
            .iter()
            .filter(move |(n, _)| n == name)
            .map(|(_, b)| b.as_slice())
    }

    /// The number of function imports.
    #[must_use]
    pub fn n_imported_funcs(&self) -> usize {
        self.n_func_imports
    }

    /// The number of global imports.
    #[must_use]
    pub fn n_imported_globals(&self) -> usize {
        self.n_global_imports
    }

    /// Whether the module imports its linear memory.
    #[must_use]
    pub fn imports_memory(&self) -> bool {
        self.n_mem_imports != 0
    }

    /// The module's first memory type (imported or defined), if any.
    #[must_use]
    pub fn memory_type(&self) -> Option<MemType> {
        self.mems.first().copied()
    }

    /// Calls function `index` with `args` over a fresh, throwaway instance.
    ///
    /// # Errors
    /// Returns `WasmRtError` on instantiation failure, a type mismatch or a trap.
    pub fn call(&self, index: u32, args: &[Val]) -> Result<Vec<Val>, WasmRtError> {
        let mut inst = Instance::with_stub_imports(self)?;
        inst.call(index, args)
    }
}

#[cfg(test)]
mod tests;
