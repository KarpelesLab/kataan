//! Reference types (function references and GC proposals): heap types,
//! nullable and non-null references, and the subtyping between them.
//!
//! A defined heap type names a type of the type section by index (in a
//! module) or by canonical type id (in a [`Store`](super::Store), where
//! iso-recursively equal types share one id). Its variant records the kind
//! of the definition — function, struct or array — so a reference's family
//! (`func`, `extern`, `any`, `exn`) is known from the type alone.

/// A heap type: what a reference points to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum HeapType {
    /// `func`: any function.
    Func,
    /// `nofunc`: the bottom of the function hierarchy.
    NoFunc,
    /// `extern`: any host reference.
    Extern,
    /// `noextern`: the bottom of the extern hierarchy.
    NoExtern,
    /// `any`: the top of the internal (GC) hierarchy.
    Any,
    /// `eq`: references comparable with `ref.eq`.
    Eq,
    /// `i31`: an unboxed 31-bit integer.
    I31,
    /// `struct`: any struct.
    Struct,
    /// `array`: any array.
    Array,
    /// `none`: the bottom of the internal hierarchy.
    None,
    /// `exn`: an exception.
    Exn,
    /// `noexn`: the bottom of the exception hierarchy.
    NoExn,
    /// A defined function type.
    DefFunc(u32),
    /// A defined struct type.
    DefStruct(u32),
    /// A defined array type.
    DefArray(u32),
}

/// The four disjoint reference hierarchies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Family {
    /// `func` and its subtypes.
    Func,
    /// `extern`.
    Extern,
    /// `any` (`eq`, `i31`, structs, arrays).
    Any,
    /// `exn`.
    Exn,
}

impl HeapType {
    /// The hierarchy this heap type belongs to.
    #[must_use]
    pub fn family(self) -> Family {
        match self {
            HeapType::Func | HeapType::NoFunc | HeapType::DefFunc(_) => Family::Func,
            HeapType::Extern | HeapType::NoExtern => Family::Extern,
            HeapType::Exn | HeapType::NoExn => Family::Exn,
            _ => Family::Any,
        }
    }

    /// The bottom type of this heap type's hierarchy.
    #[must_use]
    pub fn bottom(self) -> HeapType {
        match self.family() {
            Family::Func => HeapType::NoFunc,
            Family::Extern => HeapType::NoExtern,
            Family::Exn => HeapType::NoExn,
            Family::Any => HeapType::None,
        }
    }

    /// The top type of this heap type's hierarchy.
    #[must_use]
    pub fn top(self) -> HeapType {
        match self.family() {
            Family::Func => HeapType::Func,
            Family::Extern => HeapType::Extern,
            Family::Exn => HeapType::Exn,
            Family::Any => HeapType::Any,
        }
    }

    /// The type index of a defined heap type.
    #[must_use]
    pub fn def_index(self) -> Option<u32> {
        match self {
            HeapType::DefFunc(i) | HeapType::DefStruct(i) | HeapType::DefArray(i) => Some(i),
            _ => None,
        }
    }

    /// This defined heap type with its index replaced by `f(index)`.
    #[must_use]
    pub fn map_def(self, f: impl FnOnce(u32) -> u32) -> HeapType {
        match self {
            HeapType::DefFunc(i) => HeapType::DefFunc(f(i)),
            HeapType::DefStruct(i) => HeapType::DefStruct(f(i)),
            HeapType::DefArray(i) => HeapType::DefArray(f(i)),
            h => h,
        }
    }

    /// Whether `self <: other` among abstract heap types, defined types
    /// related to them by kind only; `def_sub(a, b)` decides between two
    /// defined types (declared subtyping, or type equality).
    pub fn sub_of(self, other: HeapType, def_sub: &dyn Fn(u32, u32) -> bool) -> bool {
        use HeapType as H;
        if self == other {
            return true;
        }
        match (self, other) {
            (H::DefFunc(a), H::DefFunc(b))
            | (H::DefStruct(a), H::DefStruct(b))
            | (H::DefArray(a), H::DefArray(b)) => def_sub(a, b),
            (H::NoFunc, o) => o.family() == Family::Func,
            (H::NoExtern, H::Extern) | (H::NoExn, H::Exn) => true,
            (H::None, o) => o.family() == Family::Any,
            (H::DefFunc(_), H::Func) => true,
            (H::DefStruct(_), H::Struct | H::Eq | H::Any) => true,
            (H::DefArray(_), H::Array | H::Eq | H::Any) => true,
            (H::I31 | H::Struct | H::Array, H::Eq | H::Any) => true,
            (H::Eq, H::Any) => true,
            _ => false,
        }
    }
}

/// A reference type: a heap type and whether `null` is a value of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RefType {
    /// Whether the reference may be null.
    pub nullable: bool,
    /// What it points to.
    pub heap: HeapType,
}

impl RefType {
    /// `(ref null h)`.
    #[must_use]
    pub const fn null(heap: HeapType) -> RefType {
        RefType {
            nullable: true,
            heap,
        }
    }

    /// `(ref h)`.
    #[must_use]
    pub const fn non_null(heap: HeapType) -> RefType {
        RefType {
            nullable: false,
            heap,
        }
    }

    /// Whether `self <: other` (see [`HeapType::sub_of`]).
    pub fn sub_of(self, other: RefType, def_sub: &dyn Fn(u32, u32) -> bool) -> bool {
        (!self.nullable || other.nullable) && self.heap.sub_of(other.heap, def_sub)
    }
}

/// A field's storage: a value type, or a packed `i8`/`i16`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum StorageType {
    /// A full value.
    Val(super::ValType),
    /// A packed 8-bit integer.
    I8,
    /// A packed 16-bit integer.
    I16,
}

impl StorageType {
    /// The value type a field of this storage reads as (`i32` when packed).
    #[must_use]
    pub fn unpacked(self) -> super::ValType {
        match self {
            StorageType::Val(t) => t,
            StorageType::I8 | StorageType::I16 => super::ValType::I32,
        }
    }

    /// This storage with defined heap type indices mapped by `f`.
    #[must_use]
    pub fn map_def(self, f: impl FnOnce(u32) -> u32) -> StorageType {
        match self {
            StorageType::Val(t) => StorageType::Val(t.map_def(f)),
            s => s,
        }
    }
}

/// A struct field or the array element: storage plus mutability.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FieldType {
    /// What the field holds.
    pub storage: StorageType,
    /// Whether `struct.set`/`array.set` may write it.
    pub mutable: bool,
}

/// The composite part of a type definition.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CompType {
    /// A function type.
    Func(super::FuncType),
    /// A struct type: its fields.
    Struct(alloc::vec::Vec<FieldType>),
    /// An array type: its element.
    Array(FieldType),
}

/// A type definition: a composite type, its declared supertype and whether
/// it is final (no subtypes may be declared).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SubType {
    /// Whether the type is final.
    pub is_final: bool,
    /// The declared supertype's index, if any.
    pub sup: Option<u32>,
    /// The structure.
    pub comp: CompType,
}

impl SubType {
    /// The heap type naming type `idx` with this definition.
    #[must_use]
    pub fn heap(&self, idx: u32) -> HeapType {
        match self.comp {
            CompType::Func(_) => HeapType::DefFunc(idx),
            CompType::Struct(_) => HeapType::DefStruct(idx),
            CompType::Array(_) => HeapType::DefArray(idx),
        }
    }

    /// This definition with every type index (references and the
    /// supertype) mapped by `f`.
    #[must_use]
    pub fn map_def(&self, f: &dyn Fn(u32) -> u32) -> SubType {
        let vt = |t: super::ValType| t.map_def(f);
        let field = |x: FieldType| FieldType {
            storage: x.storage.map_def(f),
            mutable: x.mutable,
        };
        SubType {
            is_final: self.is_final,
            sup: self.sup.map(f),
            comp: match &self.comp {
                CompType::Func(ft) => CompType::Func(super::FuncType {
                    params: ft.params.iter().map(|t| vt(*t)).collect(),
                    results: ft.results.iter().map(|t| vt(*t)).collect(),
                }),
                CompType::Struct(fs) => CompType::Struct(fs.iter().map(|x| field(*x)).collect()),
                CompType::Array(x) => CompType::Array(field(*x)),
            },
        }
    }
}

/// The marker bit of a rec-group-local index in a canonical group key.
pub(crate) const REC_LOCAL: u32 = 0x8000_0000;

/// The canonical key of a recursion group: its definitions with references
/// into the group made group-relative (`REC_LOCAL | offset`) and references
/// outside it replaced by `outer(index)` — an id that already identifies
/// that type up to equivalence. Two groups are iso-recursively equal
/// exactly when their keys are.
pub(crate) fn group_key(
    defs: &[SubType],
    start: u32,
    outer: &dyn Fn(u32) -> u32,
) -> alloc::vec::Vec<SubType> {
    let end = start + defs.len() as u32;
    let map = |i: u32| {
        if (start..end).contains(&i) {
            REC_LOCAL | (i - start)
        } else {
            outer(i)
        }
    };
    defs.iter().map(|d| d.map_def(&map)).collect()
}

/// A store's canonical types: every recursion group instantiated in it,
/// once per iso-recursive equivalence class, with references by canonical
/// id. Ids never change (types are never freed: they are small and shared).
#[derive(Debug, Default, Clone)]
pub(crate) struct TypeRegistry {
    groups: alloc::collections::BTreeMap<alloc::vec::Vec<SubType>, u32>,
    /// Each canonical type's definition (indices are canonical ids).
    pub(crate) defs: alloc::vec::Vec<SubType>,
}

impl TypeRegistry {
    /// The canonical id of each type of module `m`.
    pub(crate) fn intern_module(&mut self, m: &super::Module) -> alloc::vec::Vec<u32> {
        let mut ids: alloc::vec::Vec<u32> = alloc::vec::Vec::with_capacity(m.defs.len());
        let mut i = 0usize;
        while i < m.defs.len() {
            let (start, len) = m.rec_group[i];
            let end = ((start + len) as usize).min(m.defs.len());
            let key = group_key(&m.defs[i..end], start, &|j| {
                ids.get(j as usize).copied().unwrap_or(j)
            });
            let base = self.intern_group(key);
            for k in 0..len {
                ids.push(base + k);
            }
            i = end;
        }
        ids
    }

    fn intern_group(&mut self, key: alloc::vec::Vec<SubType>) -> u32 {
        if let Some(b) = self.groups.get(&key) {
            return *b;
        }
        let base = self.defs.len() as u32;
        for d in &key {
            self.defs.push(d.map_def(&|x| {
                if x & REC_LOCAL != 0 {
                    base + (x & !REC_LOCAL)
                } else {
                    x
                }
            }));
        }
        self.groups.insert(key, base);
        base
    }

    /// The canonical id of a standalone (final, no supertype) function type
    /// whose references are abstract or already canonical.
    pub(crate) fn intern_func(&mut self, ft: &super::FuncType) -> u32 {
        self.intern_group(alloc::vec![SubType {
            is_final: true,
            sup: None,
            comp: CompType::Func(ft.clone()),
        }])
    }

    /// Whether canonical type `a` is `b` or declares it as a (transitive)
    /// supertype.
    pub(crate) fn sub(&self, a: u32, b: u32) -> bool {
        let mut cur = Some(a);
        let mut steps = 0;
        while let Some(x) = cur {
            if x == b {
                return true;
            }
            steps += 1;
            if steps > self.defs.len() {
                return false;
            }
            cur = self.defs.get(x as usize).and_then(|d| d.sup);
        }
        false
    }

    /// `a <: b` between store-level (canonical) value types.
    pub(crate) fn val_sub(&self, a: super::ValType, b: super::ValType) -> bool {
        a.sub_of(b, &|x, y| self.sub(x, y))
    }
}
