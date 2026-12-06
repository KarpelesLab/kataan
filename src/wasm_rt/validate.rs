//! Module validation (WebAssembly 2.0) and the lowering of function bodies
//! into the interpreter's [`Op`] array.
//!
//! The body checker is the spec appendix's algorithm — an operand stack of
//! (possibly unknown) value types plus a control stack — extended to emit code
//! as it goes: each control frame remembers where its label points (the loop
//! head, or a list of forward jumps to patch at `end`), and the operand-stack
//! height at entry, which becomes the branch's `height`.

use super::decode::{
    MAX_PAGES, RawBody, Reader, heap_type, is_val_type_byte, module_kinds, val_type,
};
use super::types::{CompType, FieldType, StorageType, SubType, group_key};
use super::{
    BrTarget, Code, ConstExpr, ConstOp, DataMode, ElemMode, ExternKind, FEATURE_BULK,
    FEATURE_EXCEPTIONS, FEATURE_EXTENDED_CONST, FEATURE_MULTI_MEMORY, FEATURE_MULTI_VALUE,
    FEATURE_REF_TYPES, FEATURE_RELAXED_SIMD, FEATURE_SAT, FEATURE_SIGN_EXT, FEATURE_SIMD,
    FEATURE_TAIL_CALL, FEATURE_THREADS, FuncType, Handler, ImportDesc, MemArg, Module, Op, Region,
    Val, ValType, WasmRtError, simd,
};
use super::{FEATURE_FUNC_REFS, FEATURE_GC, FEATURE_MEMORY64, HeapType, RefType};
use alloc::vec;
use alloc::vec::Vec;

fn err<T>(m: &'static str) -> Result<T, WasmRtError> {
    Err(WasmRtError(m))
}

/// Validates the module-level structure, then every function body (lowering
/// each into `m.code`).
pub(crate) fn validate_module(m: &mut Module, bodies: &[RawBody]) -> Result<(), WasmRtError> {
    let n_types = m.types.len();
    m.type_class = type_classes(m);
    check_subtypes(m)?;
    for &t in &m.funcs {
        if t as usize >= n_types {
            return err("unknown type");
        }
        if !m.is_func_type(t) {
            return err("type mismatch");
        }
    }
    // Globals constant expressions may read: imported ones (2.0), or with
    // GC every global (an initializer reads only earlier ones, below).
    let n_const_globals = if m.limits.gc {
        m.globals.len()
    } else {
        m.n_global_imports
    };
    // A table of a non-nullable element type needs an initializer.
    let n_imported_tables = m.n_table_imports;
    for (i, t) in m.tables.iter().enumerate().skip(n_imported_tables) {
        let init = m
            .table_inits
            .get(i - n_imported_tables)
            .and_then(Option::as_ref);
        match init {
            Some(e) => check_const(m, e, t.elem, n_const_globals)?,
            None if !t.elem.defaultable() => return err("type mismatch"),
            None => {}
        }
    }
    for t in &m.tables {
        if let Some(max) = t.max
            && max < t.min
        {
            return err("size minimum must not be greater than maximum");
        }
        // (A table64's sizes are only checked against the caps when it is
        // instantiated: a module declaring a huge one still validates.)
        if !t.addr64
            && t.min > u64::from(m.limits.max_table_elems)
            && m.limits.max_table_elems != u32::MAX
        {
            // A declared size beyond the configured cap is a resource limit,
            // not a validation error in the spec sense, but it must not
            // allocate.
            return err("table size exceeds limit");
        }
    }
    if m.mems.len() > 1 && !m.limits.multi_memory {
        return err("multiple memories");
    }
    for mt in &m.mems {
        // 2^16 pages of 64 KiB for an `i32` memory, 2^48 for a memory64.
        let cap = if mt.addr64 {
            1u64 << 48
        } else {
            u64::from(MAX_PAGES)
        };
        if mt.min > cap || mt.max.is_some_and(|x| x > cap) {
            return err("memory size must be at most 65536 pages (4GiB), 2^48 for memory64");
        }
        if let Some(max) = mt.max
            && max < mt.min
        {
            return err("size minimum must not be greater than maximum");
        }
        if mt.shared && mt.max.is_none() {
            return err("shared memory must have maximum");
        }
        if !mt.addr64 && mt.min > u64::from(m.limits.max_mem_pages) {
            return err("memory size exceeds limit");
        }
    }

    // C.refs: every function index mentioned outside function bodies (in
    // element segments, exports and global initializers).
    let n_funcs = m.funcs.len();
    let mut refs = vec![false; n_funcs];
    let mut note = |e: &ConstExpr| {
        for op in &e.0 {
            if let ConstOp::RefFunc(f) = op
                && let Some(slot) = refs.get_mut(*f as usize)
            {
                *slot = true;
            }
        }
    };
    for g in &m.global_inits {
        note(g);
    }
    for e in &m.elems {
        for it in &e.items {
            note(it);
        }
    }
    for ex in &m.exports {
        if ex.kind == ExternKind::Func
            && let Some(slot) = refs.get_mut(ex.index as usize)
        {
            *slot = true;
        }
    }

    // Globals: initializers see only the imported globals.
    let uses_arith = |e: &ConstExpr| e.0.iter().any(|o| matches!(o, ConstOp::Arith(_)));
    let extended = m.global_inits.iter().any(uses_arith)
        || m.elems.iter().any(|e| {
            e.items.iter().any(uses_arith)
                || matches!(&e.mode, ElemMode::Active { offset, .. } if uses_arith(offset))
        })
        || m.datas
            .iter()
            .any(|d| matches!(&d.mode, DataMode::Active { offset, .. } if uses_arith(offset)));
    for (i, init) in m.global_inits.iter().enumerate() {
        let gt = m.globals[m.n_global_imports + i];
        // (With GC, an initializer may read any earlier immutable global.)
        let visible = if m.limits.gc {
            m.n_global_imports + i
        } else {
            m.n_global_imports
        };
        check_const(m, init, gt.ty, visible)?;
    }
    for e in &m.elems {
        if let ElemMode::Active { table, offset } = &e.mode {
            let t = m
                .tables
                .get(*table as usize)
                .ok_or(WasmRtError("unknown table"))?;
            if !m.val_sub(e.ty, t.elem) {
                return err("type mismatch");
            }
            check_const(m, offset, t.addr_type(), n_const_globals)?;
        }
        for it in &e.items {
            check_const(m, it, e.ty, n_const_globals)?;
        }
    }
    for d in &m.datas {
        if let DataMode::Active { mem, offset } = &d.mode {
            let Some(mt) = m.mems.get(*mem as usize) else {
                return err("unknown memory");
            };
            check_const(m, offset, mt.addr_type(), n_const_globals)?;
        }
    }
    if let Some(s) = m.start {
        let ty = m.func_type(s).ok_or(WasmRtError("unknown function"))?;
        if !ty.params.is_empty() || !ty.results.is_empty() {
            return err("start function");
        }
    }
    for imp in &m.imports {
        if let ImportDesc::Func(t) | ImportDesc::Tag(t) = imp.desc {
            if t as usize >= n_types {
                return err("unknown type");
            }
            if !m.is_func_type(t) {
                return err("type mismatch");
            }
        }
    }
    for (i, ex) in m.exports.iter().enumerate() {
        let ok = match ex.kind {
            ExternKind::Func => (ex.index as usize) < n_funcs,
            ExternKind::Table => (ex.index as usize) < m.tables.len(),
            ExternKind::Memory => (ex.index as usize) < m.mems.len(),
            ExternKind::Global => (ex.index as usize) < m.globals.len(),
            ExternKind::Tag => (ex.index as usize) < m.tags.len(),
        };
        if !ok {
            return err(match ex.kind {
                ExternKind::Func => "unknown function",
                ExternKind::Table => "unknown table",
                ExternKind::Memory => "unknown memory",
                ExternKind::Global => "unknown global",
                ExternKind::Tag => "unknown tag",
            });
        }
        if m.exports[..i].iter().any(|e| e.name == ex.name) {
            return err("duplicate export name");
        }
    }

    // Tags: a function type with no results.
    for &t in &m.tags {
        if !m.is_func_type(t) {
            return err("type mismatch");
        }
        let ft = m.types.get(t as usize).ok_or(WasmRtError("unknown type"))?;
        if !ft.results.is_empty() {
            return err("non-empty tag result type");
        }
    }
    let mut feats = if extended { FEATURE_EXTENDED_CONST } else { 0 };
    if !m.tags.is_empty() {
        feats |= FEATURE_EXCEPTIONS;
    }
    if m.types.iter().any(|t| t.results.len() > 1) {
        feats |= FEATURE_MULTI_VALUE;
    }
    if m.tables.len() > 1
        || m.tables.iter().any(|t| t.elem == ValType::EXTERNREF)
        || m.globals.iter().any(|g| g.ty.is_ref())
        || m.types
            .iter()
            .any(|t| t.params.iter().chain(&t.results).any(|v| v.is_ref()))
    {
        feats |= FEATURE_REF_TYPES;
    }
    if m.data_count.is_some()
        || m.datas.iter().any(|d| d.mode == DataMode::Passive)
        || m.elems
            .iter()
            .any(|e| !matches!(e.mode, ElemMode::Active { table: 0, .. }))
    {
        feats |= FEATURE_BULK;
    }
    if m.globals.iter().any(|g| g.ty == ValType::V128)
        || m.types.iter().any(|t| {
            t.params
                .iter()
                .chain(&t.results)
                .any(|v| *v == ValType::V128)
        })
    {
        feats |= FEATURE_SIMD;
    }
    if m.mems.iter().any(|t| t.shared) {
        feats |= FEATURE_THREADS;
    }
    if m.mems.len() > 1 {
        feats |= FEATURE_MULTI_MEMORY;
    }
    if m.mems.iter().any(|t| t.addr64) || m.tables.iter().any(|t| t.addr64) {
        feats |= FEATURE_MEMORY64;
    }
    let mut code = Vec::with_capacity(bodies.len());
    for (i, body) in bodies.iter().enumerate() {
        let ty = m.types[m.funcs[m.n_func_imports + i] as usize].clone();
        let (c, f) = lower_body(m, &refs, &ty, body)?;
        feats |= f;
        code.push(c);
    }
    m.code = code;
    m.features = feats;
    Ok(())
}

/// Type-checks a constant expression producing `expect`, where `global.get`
/// may reference only globals below `n_globals_visible` (and only immutable
/// ones).
fn check_const(
    m: &Module,
    e: &ConstExpr,
    expect: ValType,
    n_globals_visible: usize,
) -> Result<(), WasmRtError> {
    let mut stack: Vec<ValType> = Vec::new();
    for &op in &e.0 {
        match op {
            ConstOp::Const(t, _) | ConstOp::RefNull(t) => stack.push(t),
            ConstOp::RefFunc(f) => {
                let t = *m
                    .funcs
                    .get(f as usize)
                    .ok_or(WasmRtError("unknown function"))?;
                stack.push(ValType::Ref(RefType::non_null(HeapType::DefFunc(t))));
            }
            ConstOp::GlobalGet(g) => {
                let gt = m
                    .globals
                    .get(g as usize)
                    .filter(|_| (g as usize) < n_globals_visible)
                    .ok_or(WasmRtError("unknown global"))?;
                if gt.mutable {
                    return err("constant expression required");
                }
                stack.push(gt.ty);
            }
            ConstOp::StructNew(t) | ConstOp::StructNewDefault(t) => {
                let fs = struct_fields(m, t)?;
                if let ConstOp::StructNew(_) = op {
                    for f in fs.iter().rev() {
                        let want = f.storage.unpacked();
                        match stack.pop() {
                            Some(x) if m.val_sub(x, want) => {}
                            _ => return err("type mismatch"),
                        }
                    }
                } else if fs.iter().any(|f| !f.storage.unpacked().defaultable()) {
                    return err("type mismatch");
                }
                stack.push(def_ref(m, t, false));
            }
            ConstOp::ArrayNew(t) | ConstOp::ArrayNewDefault(t) | ConstOp::ArrayNewFixed(t, _) => {
                let et = array_field(m, t)?.storage.unpacked();
                let n_elems = match op {
                    ConstOp::ArrayNew(_) => 1,
                    ConstOp::ArrayNewFixed(_, n) => n as usize,
                    _ => 0,
                };
                if !matches!(op, ConstOp::ArrayNewFixed(..)) && stack.pop() != Some(ValType::I32) {
                    return err("type mismatch");
                }
                if matches!(op, ConstOp::ArrayNewDefault(_)) && !et.defaultable() {
                    return err("type mismatch");
                }
                for _ in 0..n_elems {
                    match stack.pop() {
                        Some(x) if m.val_sub(x, et) => {}
                        _ => return err("type mismatch"),
                    }
                }
                stack.push(def_ref(m, t, false));
            }
            ConstOp::RefI31 => {
                if stack.pop() != Some(ValType::I32) {
                    return err("type mismatch");
                }
                stack.push(ValType::Ref(RefType::non_null(HeapType::I31)));
            }
            ConstOp::AnyConvertExtern | ConstOp::ExternConvertAny => {
                let (from, to) = if matches!(op, ConstOp::AnyConvertExtern) {
                    (super::Family::Extern, HeapType::Any)
                } else {
                    (super::Family::Any, HeapType::Extern)
                };
                match stack.pop() {
                    Some(ValType::Ref(rt)) if rt.heap.family() == from => {
                        stack.push(ValType::Ref(RefType {
                            nullable: rt.nullable,
                            heap: to,
                        }))
                    }
                    _ => return err("type mismatch"),
                }
            }
            ConstOp::Arith(op) => {
                // Extended constant expressions: i32/i64 add, sub, mul.
                let t = if op <= 0x6c {
                    ValType::I32
                } else {
                    ValType::I64
                };
                let b = stack.pop();
                let a = stack.pop();
                if a != Some(t) || b != Some(t) {
                    return err("type mismatch");
                }
                stack.push(t);
            }
        }
    }
    if stack.len() != 1 || !m.val_sub(stack[0], expect) {
        return err("type mismatch");
    }
    Ok(())
}

/// Each type's equivalence class (see `Module::type_class`): recursion
/// groups are compared by their canonical keys, references to earlier
/// groups standing for those types' classes.
fn type_classes(m: &Module) -> Vec<u32> {
    let mut class: Vec<u32> = Vec::with_capacity(m.defs.len());
    let mut seen: alloc::collections::BTreeMap<Vec<SubType>, u32> =
        alloc::collections::BTreeMap::new();
    let mut i = 0usize;
    while i < m.defs.len() {
        let (start, len) = m.rec_group[i];
        let end = (start + len) as usize;
        let key = group_key(&m.defs[i..end], start, &|j| {
            class.get(j as usize).copied().unwrap_or(j)
        });
        let base = *seen.entry(key).or_insert(start);
        for k in 0..len {
            class.push(base + k);
        }
        i = end;
    }
    class
}

/// The declared supertypes: earlier, not final, and structurally matched.
fn check_subtypes(m: &Module) -> Result<(), WasmRtError> {
    for (i, d) in m.defs.iter().enumerate() {
        let Some(s) = d.sup else { continue };
        let Some(sd) = m.defs.get(s as usize).filter(|_| (s as usize) < i) else {
            return err("unknown type");
        };
        if sd.is_final {
            return err("sub type");
        }
        let ok = match (&d.comp, &sd.comp) {
            (CompType::Func(a), CompType::Func(b)) => {
                a.params.len() == b.params.len()
                    && a.results.len() == b.results.len()
                    && b.params
                        .iter()
                        .zip(&a.params)
                        .all(|(x, y)| m.val_sub(*x, *y))
                    && a.results
                        .iter()
                        .zip(&b.results)
                        .all(|(x, y)| m.val_sub(*x, *y))
            }
            (CompType::Struct(a), CompType::Struct(b)) => {
                a.len() >= b.len() && a.iter().zip(b).all(|(x, y)| m.field_sub(*x, *y))
            }
            (CompType::Array(a), CompType::Array(b)) => m.field_sub(*a, *b),
            _ => false,
        };
        if !ok {
            return err("sub type");
        }
    }
    Ok(())
}

impl Module {
    /// Whether type index `t` is a function type.
    pub(crate) fn is_func_type(&self, t: u32) -> bool {
        matches!(
            self.defs.get(t as usize).map(|d| &d.comp),
            Some(CompType::Func(_))
        )
    }

    /// Whether defined type `a` is a subtype of `b` (equal, or `b` is on
    /// `a`'s declared supertype chain, up to type equivalence).
    pub(crate) fn def_sub(&self, a: u32, b: u32) -> bool {
        let class = |i: u32| self.type_class.get(i as usize).copied().unwrap_or(i);
        let target = class(b);
        let mut cur = Some(a);
        let mut steps = 0;
        while let Some(x) = cur {
            if class(x) == target {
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

    /// `a <: b` between value types of this module.
    pub(crate) fn val_sub(&self, a: ValType, b: ValType) -> bool {
        a.sub_of(b, &|x, y| self.def_sub(x, y))
    }

    /// Two value types are the same type (mutual subtypes).
    pub(crate) fn val_eq(&self, a: ValType, b: ValType) -> bool {
        self.val_sub(a, b) && self.val_sub(b, a)
    }

    /// Field subtyping: same mutability; a mutable field's storage is
    /// invariant, an immutable one's covariant.
    pub(crate) fn field_sub(&self, a: FieldType, b: FieldType) -> bool {
        if a.mutable != b.mutable {
            return false;
        }
        match (a.storage, b.storage) {
            (StorageType::Val(x), StorageType::Val(y)) => {
                if a.mutable {
                    self.val_eq(x, y)
                } else {
                    self.val_sub(x, y)
                }
            }
            (x, y) => x == y,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Func,
    Block,
    Loop,
    If,
    Else,
    /// A legacy `try` body (before any `catch`).
    Try,
    /// A legacy `catch` body (more clauses may follow).
    Catch,
    /// A legacy `catch_all` body (the last clause).
    CatchAll,
    TryTable,
}

/// A forward reference to patch with a label's end pc.
#[derive(Clone, Copy)]
enum Fixup {
    Op(usize),
    Target(usize),
    /// A `try_table` clause: `(region, handler)`.
    Handler(usize, usize),
    /// A `br_on_cast`'s entry in the cast table.
    Cast(usize),
}

struct Ctrl {
    kind: Kind,
    start: Vec<ValType>,
    end: Vec<ValType>,
    height: usize,
    /// The operand stack's height in interpreter slots at entry (a `v128`
    /// takes two slots).
    slot_height: usize,
    unreachable: bool,
    /// For a loop: its head pc.
    head: u32,
    /// The `IfFalse` op of an `if`, patched at `else`/`end`.
    if_op: Option<usize>,
    fixups: Vec<Fixup>,
    /// A `try`/`try_table`: its exception region.
    region: Option<usize>,
    /// How many exception regions cover code directly inside this block (a
    /// `delegate` to this label hands over to the innermost of them).
    active_len: usize,
    /// The local-initialization log's height at entry.
    init_height: usize,
}

/// `None` is the spec's `Unknown` (from a polymorphic stack).
type Opd = Option<ValType>;

struct Checker<'m> {
    m: &'m Module,
    refs: &'m [bool],
    locals: Vec<ValType>,
    /// The slot offset of each local in the frame.
    local_slots: Vec<u32>,
    /// The frame's total local slots (parameters included).
    n_local_slots: u32,
    vals: Vec<Opd>,
    /// The operand stack's height in slots (an unknown operand counts one).
    slots: usize,
    /// The `v128` constant pool of the function being lowered.
    v128s: Vec<u128>,
    ctrls: Vec<Ctrl>,
    ops: Vec<Op>,
    targets: Vec<BrTarget>,
    features: u32,
    /// Exception regions, in body-start order.
    regions: Vec<Region>,
    /// The regions whose bodies are open, innermost last.
    active: Vec<u32>,
    /// Whether each local is initialized (non-defaultable locals start
    /// out uninitialized).
    inited: Vec<bool>,
    /// The non-defaultable locals initialized so far, in order (reset at
    /// the end of the block that set them).
    init_log: Vec<u32>,
    /// `br_on_cast` targets.
    casts: Vec<super::CastBr>,
}

impl Checker<'_> {
    fn push(&mut self, t: ValType) {
        self.push_opd(Some(t));
    }

    fn push_opd(&mut self, t: Opd) {
        self.slots += t.map_or(1, ValType::width);
        self.vals.push(t);
    }

    fn pop(&mut self) -> Result<Opd, WasmRtError> {
        let c = self.ctrls.last().ok_or(WasmRtError("type mismatch"))?;
        if self.vals.len() == c.height {
            if c.unreachable {
                return Ok(None);
            }
            return err("type mismatch");
        }
        let t = self.vals.pop().flatten();
        self.slots -= t.map_or(1, ValType::width);
        Ok(t)
    }

    fn pop_expect(&mut self, t: ValType) -> Result<Opd, WasmRtError> {
        let a = self.pop()?;
        match a {
            Some(x) if !self.m.val_sub(x, t) => err("type mismatch"),
            _ => Ok(a),
        }
    }

    /// Whether operand types `got` may flow where `want` is expected.
    fn all_sub(&self, got: &[ValType], want: &[ValType]) -> bool {
        got.len() == want.len() && got.iter().zip(want).all(|(a, b)| self.m.val_sub(*a, *b))
    }

    /// The function type of type index `t` (which must be one).
    fn func_type_at(&self, t: u32) -> Result<FuncType, WasmRtError> {
        if t as usize >= self.m.types.len() {
            return err("unknown type");
        }
        if !self.m.is_func_type(t) {
            return err("type mismatch");
        }
        Ok(self.m.types[t as usize].clone())
    }

    /// Marks local `i` initialized (a non-defaultable local, until the end
    /// of the enclosing block).
    fn init_local(&mut self, i: u32) {
        if let Some(slot) = self.inited.get_mut(i as usize)
            && !*slot
        {
            *slot = true;
            self.init_log.push(i);
        }
    }

    /// Forgets the initializations made since log height `h`.
    fn reset_inits(&mut self, h: usize) {
        while self.init_log.len() > h {
            if let Some(i) = self.init_log.pop() {
                self.inited[i as usize] = false;
            }
        }
    }

    fn pop_many(&mut self, ts: &[ValType]) -> Result<(), WasmRtError> {
        for t in ts.iter().rev() {
            self.pop_expect(*t)?;
        }
        Ok(())
    }

    fn push_many(&mut self, ts: &[ValType]) {
        for t in ts {
            self.push(*t);
        }
    }

    #[allow(dead_code)]
    fn pop_ref(&mut self) -> Result<Opd, WasmRtError> {
        match self.pop()? {
            Some(t) if !t.is_ref() => err("type mismatch"),
            x => Ok(x),
        }
    }

    fn push_ctrl(&mut self, kind: Kind, start: Vec<ValType>, end: Vec<ValType>) {
        let height = self.vals.len();
        let slot_height = self.slots;
        let head = self.ops.len() as u32;
        self.push_many(&start);
        let active_len = self.active.len();
        let init_height = self.init_log.len();
        self.ctrls.push(Ctrl {
            kind,
            start,
            end,
            height,
            slot_height,
            unreachable: false,
            head,
            if_op: None,
            fixups: Vec::new(),
            region: None,
            active_len,
            init_height,
        });
    }

    fn pop_ctrl(&mut self) -> Result<Ctrl, WasmRtError> {
        let end = self
            .ctrls
            .last()
            .ok_or(WasmRtError("type mismatch"))?
            .end
            .clone();
        self.pop_many(&end)?;
        let c = self.ctrls.last().ok_or(WasmRtError("type mismatch"))?;
        if self.vals.len() != c.height {
            return err("type mismatch");
        }
        let h = c.init_height;
        self.reset_inits(h);
        self.ctrls.pop().ok_or(WasmRtError("type mismatch"))
    }

    fn set_unreachable(&mut self) {
        if let Some(c) = self.ctrls.last_mut() {
            self.vals.truncate(c.height);
            self.slots = c.slot_height;
            c.unreachable = true;
        }
    }

    fn label(&self, depth: u32) -> Result<&Ctrl, WasmRtError> {
        let n = self.ctrls.len();
        if depth as usize >= n {
            return err("unknown label");
        }
        Ok(&self.ctrls[n - 1 - depth as usize])
    }

    fn label_types(c: &Ctrl) -> &[ValType] {
        if c.kind == Kind::Loop {
            &c.start
        } else {
            &c.end
        }
    }

    /// The branch target for label `depth`, registering a fixup `fx` when it
    /// is a forward label.
    fn target(&mut self, depth: u32, fx: Fixup) -> Result<BrTarget, WasmRtError> {
        let n_locals = self.n_local_slots;
        let n = self.ctrls.len();
        let c = &mut self.ctrls[n - 1 - depth as usize];
        let keep = if c.kind == Kind::Loop {
            &c.start
        } else {
            &c.end
        }
        .iter()
        .map(|t| t.width())
        .sum::<usize>() as u32;
        // (A legacy `catch` body's base holds its exception, below the
        // label's results.)
        let hidden = matches!(c.kind, Kind::Catch | Kind::CatchAll);
        let height = n_locals + (c.slot_height - usize::from(hidden)) as u32;
        let pc = if c.kind == Kind::Loop {
            c.head
        } else {
            c.fixups.push(fx);
            0
        };
        Ok(BrTarget { pc, height, keep })
    }

    fn emit(&mut self, op: Op) {
        self.ops.push(op);
    }

    fn block_type(&self, r: &mut Reader) -> Result<(Vec<ValType>, Vec<ValType>), WasmRtError> {
        let b = *r.bytes.get(r.pos).ok_or(WasmRtError("unexpected end"))?;
        if b == 0x40 {
            r.pos += 1;
            return Ok((Vec::new(), Vec::new()));
        }
        if is_val_type_byte(b) {
            let t = val_type(r, &module_kinds(self.m))?;
            return Ok((Vec::new(), vec![t]));
        }
        let idx = r.s33()?;
        if idx < 0 {
            return err("malformed value type");
        }
        let ft = self.func_type_at(idx as u32)?;
        Ok((ft.params, ft.results))
    }

    /// Records the features an opcode implies.
    fn note(&mut self, op: u8, sub: u32) {
        self.features |= match (op, sub) {
            (0xc0..=0xc4, _) => FEATURE_SIGN_EXT,
            (0xfc, 0..=7) => FEATURE_SAT,
            (0xfc, 8..=14) => FEATURE_BULK,
            (0xfc, _) | (0x25 | 0x26 | 0x1c | 0xd0..=0xd2, _) => FEATURE_REF_TYPES,
            _ => 0,
        };
    }

    /// A memory immediate: `(log2 alignment, memory index, offset)`. With
    /// multi-memory, flag bit 6 says a memory index follows the flags; a
    /// memory64's offset is a 64-bit LEB128.
    fn memarg_raw(&mut self, r: &mut Reader) -> Result<(u32, u32, u64), WasmRtError> {
        let flags = r.u32()?;
        let (align, mem) = if flags & 0x40 != 0 && self.m.limits.multi_memory {
            (flags & !0x40, r.u32()?)
        } else {
            (flags, 0)
        };
        // (With memory64 an offset is a u64, checked below; before, a u32.)
        let offset = if self.m.limits.memory64 {
            r.uleb(64)?
        } else {
            u64::from(r.u32()?)
        };
        let Some(mt) = self.m.mems.get(mem as usize) else {
            return err("unknown memory");
        };
        if !mt.addr64 && offset > u64::from(u32::MAX) {
            return err("offset out of range");
        }
        if mem != 0 {
            self.features |= FEATURE_MULTI_MEMORY;
        }
        Ok((align, mem, offset))
    }

    /// A memory immediate whose alignment may not exceed `natural_log2`:
    /// `(memory index, offset)`.
    fn memarg(&mut self, r: &mut Reader, natural_log2: u32) -> Result<(u32, u64), WasmRtError> {
        let (align, mem, offset) = self.memarg_raw(r)?;
        if align > natural_log2 {
            return err("alignment must not be larger than natural");
        }
        Ok((mem, offset))
    }

    /// The memory index immediate of `memory.size`/`grow`/`fill`/`copy`/
    /// `init` (a zero byte before multi-memory).
    fn mem_idx(&mut self, r: &mut Reader) -> Result<u32, WasmRtError> {
        let mem = if self.m.limits.multi_memory {
            r.u32()?
        } else {
            Checker::zero_byte(r)?;
            0
        };
        if mem as usize >= self.m.mems.len() {
            return err("unknown memory");
        }
        if mem != 0 {
            self.features |= FEATURE_MULTI_MEMORY;
        }
        Ok(mem)
    }

    fn zero_byte(r: &mut Reader) -> Result<(), WasmRtError> {
        if r.byte()? != 0 {
            return err("zero byte expected");
        }
        Ok(())
    }

    /// Memory `mem`'s address type (the index was checked).
    fn mem_at(&self, mem: u32) -> ValType {
        self.m
            .mems
            .get(mem as usize)
            .map_or(ValType::I32, super::MemType::addr_type)
    }

    /// Table `t`'s address type.
    fn table_at(&self, t: u32) -> Result<ValType, WasmRtError> {
        self.m
            .tables
            .get(t as usize)
            .map(super::TableType::addr_type)
            .ok_or(WasmRtError("unknown table"))
    }

    /// Emits a memory access with static `offset`: one past 4 GiB (a
    /// memory64's) can never be in bounds, so it lowers to a trap.
    fn emit_mem(&mut self, offset: u64, op: impl FnOnce(u32) -> Op) {
        match u32::try_from(offset) {
            Ok(o) => self.emit(op(o)),
            Err(_) => self.emit(Op::MemOob),
        }
    }

    fn table_elem(&self, t: u32) -> Result<ValType, WasmRtError> {
        self.m
            .tables
            .get(t as usize)
            .map(|t| t.elem)
            .ok_or(WasmRtError("unknown table"))
    }

    fn elem_type(&self, e: u32) -> Result<ValType, WasmRtError> {
        self.m
            .elems
            .get(e as usize)
            .map(|e| e.ty)
            .ok_or(WasmRtError("unknown elem segment"))
    }

    /// The type of tag `x`.
    fn tag_type(&self, x: u32) -> Result<&FuncType, WasmRtError> {
        self.m
            .tags
            .get(x as usize)
            .and_then(|t| self.m.types.get(*t as usize))
            .ok_or(WasmRtError("unknown tag"))
    }

    /// Opens the exception region of a `try`/`try_table` body starting here.
    fn open_region(&mut self) -> usize {
        let ri = self.regions.len();
        self.regions.push(Region {
            start: self.ops.len() as u32,
            end: 0,
            next: self.active.last().copied(),
            handlers: Vec::new(),
        });
        self.active.push(ri as u32);
        if let Some(f) = self.ctrls.last_mut() {
            f.region = Some(ri);
            f.active_len = self.active.len();
        }
        self.features |= FEATURE_EXCEPTIONS;
        ri
    }

    /// Closes the body of region `ri` here.
    fn close_region(&mut self, ri: usize) {
        self.regions[ri].end = self.ops.len() as u32;
        self.active.pop();
    }

    /// The `(frame-relative) slot height` under a legacy `catch` body.
    fn catch_base(&self, f: &Ctrl) -> usize {
        self.n_local_slots as usize + f.slot_height - usize::from(f.kind != Kind::Try)
    }

    fn need_data(&self, d: u32) -> Result<(), WasmRtError> {
        let n = self
            .m
            .data_count
            .ok_or(WasmRtError("data count section required"))?;
        if d >= n {
            return err("unknown data segment");
        }
        Ok(())
    }
}

/// Validates one function body against its type and lowers it.
fn lower_body(
    m: &Module,
    refs: &[bool],
    ty: &FuncType,
    body: &RawBody,
) -> Result<(Code, u32), WasmRtError> {
    let mut locals = ty.params.clone();
    locals.extend_from_slice(&body.locals);
    let mut local_slots = Vec::with_capacity(locals.len());
    let mut at = 0u32;
    for t in &locals {
        local_slots.push(at);
        at += t.width() as u32;
    }
    let mut c = Checker {
        m,
        refs,
        locals,
        local_slots,
        n_local_slots: at,
        vals: Vec::new(),
        slots: 0,
        v128s: Vec::new(),
        ctrls: Vec::new(),
        ops: Vec::new(),
        targets: Vec::new(),
        features: 0,
        regions: Vec::new(),
        active: Vec::new(),
        inited: Vec::new(),
        init_log: Vec::new(),
        casts: Vec::new(),
    };
    c.inited = c
        .locals
        .iter()
        .enumerate()
        .map(|(i, t)| i < ty.params.len() || t.defaultable())
        .collect();
    if c.locals.iter().any(|t| t.is_ref()) {
        c.features |= FEATURE_REF_TYPES;
    }
    if c.locals.contains(&ValType::V128) {
        c.features |= FEATURE_SIMD;
    }
    c.ctrls.push(Ctrl {
        kind: Kind::Func,
        start: Vec::new(),
        end: ty.results.clone(),
        height: 0,
        slot_height: 0,
        unreachable: false,
        head: 0,
        if_op: None,
        fixups: Vec::new(),
        region: None,
        active_len: 0,
        init_height: 0,
    });
    let mut r = Reader::new(body.code);
    loop {
        if r.done() {
            return err("unexpected end");
        }
        let op = r.byte()?;
        step(&mut c, &mut r, op)?;
        if c.ctrls.is_empty() {
            break;
        }
    }
    if !r.done() {
        return err("section size mismatch");
    }
    let features = c.features;
    let width = |ts: &[ValType]| ts.iter().map(|t| t.width()).sum::<usize>() as u32;
    let mut local_init = Vec::with_capacity(body.locals.len());
    for t in &body.locals {
        Val::default_of(*t).push_slots(&mut local_init);
    }
    Ok((
        Code {
            local_init,
            n_params: width(&ty.params),
            n_results: width(&ty.results),
            v128s: c.v128s,
            ops: c.ops,
            targets: c.targets,
            regions: c.regions,
            casts: c.casts,
        },
        features,
    ))
}

/// Patches every forward reference of a closed frame to `pc`.
fn patch(c: &mut Checker, fixups: &[Fixup], pc: u32) {
    for f in fixups {
        match *f {
            Fixup::Op(i) => match &mut c.ops[i] {
                Op::Br(t) | Op::BrIf(t) | Op::BrOnNull(t) | Op::BrOnNonNull(t) => t.pc = pc,
                Op::Jump(p) => *p = pc,
                _ => {}
            },
            Fixup::Target(i) => c.targets[i].pc = pc,
            Fixup::Handler(r, h) => c.regions[r].handlers[h].target.pc = pc,
            Fixup::Cast(i) => c.casts[i].target.pc = pc,
        }
    }
}

use ValType::{F32, F64, I32, I64};

/// The `(inputs, output)` signature of a numeric opcode `0x45..=0xc4`.
fn num_sig(op: u8) -> Option<(&'static [ValType], ValType)> {
    Some(match op {
        0x45 => (&[I32], I32),
        0x46..=0x4f => (&[I32, I32], I32),
        0x50 => (&[I64], I32),
        0x51..=0x5a => (&[I64, I64], I32),
        0x5b..=0x60 => (&[F32, F32], I32),
        0x61..=0x66 => (&[F64, F64], I32),
        0x67..=0x69 => (&[I32], I32),
        0x6a..=0x78 => (&[I32, I32], I32),
        0x79..=0x7b => (&[I64], I64),
        0x7c..=0x8a => (&[I64, I64], I64),
        0x8b..=0x91 => (&[F32], F32),
        0x92..=0x98 => (&[F32, F32], F32),
        0x99..=0x9f => (&[F64], F64),
        0xa0..=0xa6 => (&[F64, F64], F64),
        0xa7 => (&[I64], I32),
        0xa8 | 0xa9 => (&[F32], I32),
        0xaa | 0xab => (&[F64], I32),
        0xac | 0xad => (&[I32], I64),
        0xae | 0xaf => (&[F32], I64),
        0xb0 | 0xb1 => (&[F64], I64),
        0xb2 | 0xb3 => (&[I32], F32),
        0xb4 | 0xb5 => (&[I64], F32),
        0xb6 => (&[F64], F32),
        0xb7 | 0xb8 => (&[I32], F64),
        0xb9 | 0xba => (&[I64], F64),
        0xbb => (&[F32], F64),
        0xbc => (&[F32], I32),
        0xbd => (&[F64], I64),
        0xbe => (&[I32], F32),
        0xbf => (&[I64], F64),
        0xc0 | 0xc1 => (&[I32], I32),
        0xc2..=0xc4 => (&[I64], I64),
        _ => return None,
    })
}

/// `(log2 natural alignment, operand type)` of a load opcode `0x28..=0x35`.
fn load_info(op: u8) -> (u32, ValType) {
    match op {
        0x28 => (2, I32),
        0x29 => (3, I64),
        0x2a => (2, F32),
        0x2b => (3, F64),
        0x2c | 0x2d => (0, I32),
        0x2e | 0x2f => (1, I32),
        0x30 | 0x31 => (0, I64),
        0x32 | 0x33 => (1, I64),
        _ => (2, I64), // 0x34 | 0x35
    }
}

/// `(log2 natural alignment, operand type)` of a store opcode `0x36..=0x3e`.
fn store_info(op: u8) -> (u32, ValType) {
    match op {
        0x36 => (2, I32),
        0x37 => (3, I64),
        0x38 => (2, F32),
        0x39 => (3, F64),
        0x3a => (0, I32),
        0x3b => (1, I32),
        0x3c => (0, I64),
        0x3d => (1, I64),
        _ => (2, I64), // 0x3e
    }
}

#[allow(clippy::too_many_lines)]
fn step(c: &mut Checker, r: &mut Reader, op: u8) -> Result<(), WasmRtError> {
    if op != 0xfc {
        c.note(op, 0);
    }
    match op {
        0x00 => {
            c.emit(Op::Unreachable);
            c.set_unreachable();
        }
        0x01 => {}
        0x02 | 0x03 => {
            let (ins, outs) = c.block_type(r)?;
            if !ins.is_empty() || outs.len() > 1 {
                c.features |= FEATURE_MULTI_VALUE;
            }
            c.pop_many(&ins)?;
            c.push_ctrl(if op == 0x02 { Kind::Block } else { Kind::Loop }, ins, outs);
        }
        0x04 => {
            let (ins, outs) = c.block_type(r)?;
            if !ins.is_empty() || outs.len() > 1 {
                c.features |= FEATURE_MULTI_VALUE;
            }
            c.pop_expect(I32)?;
            c.pop_many(&ins)?;
            c.push_ctrl(Kind::If, ins, outs);
            let at = c.ops.len();
            c.emit(Op::IfFalse(0));
            if let Some(f) = c.ctrls.last_mut() {
                f.if_op = Some(at);
            }
        }
        0x05 => {
            let is_if = c.ctrls.last().is_some_and(|f| f.kind == Kind::If);
            if !is_if {
                return err("else without if");
            }
            let mut f = c.pop_ctrl()?;
            // The then-arm falls through to the end: a forward jump.
            let at = c.ops.len();
            c.emit(Op::Jump(0));
            f.fixups.push(Fixup::Op(at));
            let else_pc = c.ops.len() as u32;
            if let Some(i) = f.if_op.take()
                && let Op::IfFalse(p) = &mut c.ops[i]
            {
                *p = else_pc;
            }
            let height = c.vals.len();
            let slot_height = c.slots;
            c.push_many(&f.start);
            c.ctrls.push(Ctrl {
                kind: Kind::Else,
                height,
                slot_height,
                unreachable: false,
                ..f
            });
        }
        0x0b => {
            let mut f = c.pop_ctrl()?;
            if f.kind == Kind::If && !c.all_sub(&f.start, &f.end) {
                return err("type mismatch");
            }
            match f.kind {
                Kind::Try | Kind::TryTable => {
                    if let Some(ri) = f.region {
                        c.close_region(ri);
                    }
                }
                Kind::Catch | Kind::CatchAll => {
                    // Move the results down over the exception slot.
                    c.slots -= 1;
                    let height = c.catch_base(&f) as u32;
                    let keep = f.end.iter().map(|t| t.width()).sum::<usize>() as u32;
                    let at = c.ops.len();
                    c.emit(Op::Br(BrTarget {
                        pc: 0,
                        height,
                        keep,
                    }));
                    f.fixups.push(Fixup::Op(at));
                }
                _ => {}
            }
            let end_pc = c.ops.len() as u32;
            if let Some(i) = f.if_op
                && let Op::IfFalse(p) = &mut c.ops[i]
            {
                *p = end_pc;
            }
            if f.kind == Kind::Func {
                patch(c, &f.fixups, end_pc);
                c.emit(Op::Return);
            } else {
                patch(c, &f.fixups, end_pc);
                c.push_many(&f.end);
            }
        }
        0x06 => {
            let (ins, outs) = c.block_type(r)?;
            if !ins.is_empty() || outs.len() > 1 {
                c.features |= FEATURE_MULTI_VALUE;
            }
            c.pop_many(&ins)?;
            c.push_ctrl(Kind::Try, ins, outs);
            c.open_region();
        }
        0x07 | 0x19 => {
            let kind = c.ctrls.last().map(|f| f.kind);
            if !matches!(kind, Some(Kind::Try | Kind::Catch)) {
                return err("catch without try");
            }
            let params = if op == 0x07 {
                let x = r.u32()?;
                Some((x, c.tag_type(x)?.params.clone()))
            } else {
                None
            };
            let mut f = c.pop_ctrl()?;
            let base = c.catch_base(&f);
            let ri = f.region.ok_or(WasmRtError("catch without try"))?;
            if f.kind == Kind::Try {
                // The body falls through to the end.
                c.close_region(ri);
                let at = c.ops.len();
                c.emit(Op::Jump(0));
                f.fixups.push(Fixup::Op(at));
            } else {
                // The previous clause ends: results down over its exception.
                c.slots -= 1;
                let keep = f.end.iter().map(|t| t.width()).sum::<usize>() as u32;
                let at = c.ops.len();
                c.emit(Op::Br(BrTarget {
                    pc: 0,
                    height: base as u32,
                    keep,
                }));
                f.fixups.push(Fixup::Op(at));
            }
            c.regions[ri].handlers.push(Handler {
                tag: params.as_ref().map(|p| p.0),
                target: BrTarget {
                    pc: c.ops.len() as u32,
                    height: base as u32,
                    keep: 0,
                },
                legacy: true,
                push_ref: false,
            });
            // The clause's body: the exception (hidden), then the payload.
            c.slots += 1;
            let start = params.map(|p| p.1).unwrap_or_default();
            let height = c.vals.len();
            let slot_height = c.slots;
            let active_len = c.active.len();
            c.ctrls.push(Ctrl {
                kind: if op == 0x07 {
                    Kind::Catch
                } else {
                    Kind::CatchAll
                },
                start: start.clone(),
                height,
                slot_height,
                unreachable: false,
                active_len,
                ..f
            });
            c.push_many(&start);
        }
        0x18 => {
            if c.ctrls.last().map(|f| f.kind) != Some(Kind::Try) {
                return err("delegate without try");
            }
            let l = r.u32()?;
            let f = c.pop_ctrl()?;
            let ri = f.region.ok_or(WasmRtError("delegate without try"))?;
            c.close_region(ri);
            let to = c.label(l)?.active_len;
            c.regions[ri].next = to.checked_sub(1).map(|i| c.active[i]);
            let end_pc = c.ops.len() as u32;
            patch(c, &f.fixups, end_pc);
            c.push_many(&f.end);
        }
        0x09 => {
            let l = r.u32()?;
            let lc = c.label(l)?;
            if !matches!(lc.kind, Kind::Catch | Kind::CatchAll) {
                return err("invalid rethrow label");
            }
            let slot = c.catch_base(lc) as u32;
            c.emit(Op::Rethrow(slot));
            c.set_unreachable();
        }
        0x08 => {
            let x = r.u32()?;
            let params = c.tag_type(x)?.params.clone();
            c.pop_many(&params)?;
            c.features |= FEATURE_EXCEPTIONS;
            c.emit(Op::Throw(x));
            c.set_unreachable();
        }
        0x0a => {
            c.pop_expect(ValType::EXNREF)?;
            c.features |= FEATURE_EXCEPTIONS;
            c.emit(Op::ThrowRef);
            c.set_unreachable();
        }
        0x1f => {
            let (ins, outs) = c.block_type(r)?;
            if !ins.is_empty() || outs.len() > 1 {
                c.features |= FEATURE_MULTI_VALUE;
            }
            let n = r.u32()? as usize;
            if n > r.bytes.len() {
                return err("unexpected end");
            }
            // The clauses' labels are those around the `try_table`.
            let ri = c.regions.len();
            let mut handlers = Vec::with_capacity(n);
            for hi in 0..n {
                let k = r.byte()?;
                let (tag, push_ref) = match k {
                    0 => (Some(r.u32()?), false),
                    1 => (Some(r.u32()?), true),
                    2 => (None, false),
                    3 => (None, true),
                    _ => return err("malformed catch clause"),
                };
                let l = r.u32()?;
                let mut want = match tag {
                    Some(x) => c.tag_type(x)?.params.clone(),
                    None => Vec::new(),
                };
                if push_ref {
                    want.push(ValType::EXNREF);
                }
                let lt = Checker::label_types(c.label(l)?).to_vec();
                if !c.all_sub(&want, &lt) {
                    return err("type mismatch");
                }
                let target = c.target(l, Fixup::Handler(ri, hi))?;
                handlers.push(Handler {
                    tag,
                    target,
                    legacy: false,
                    push_ref,
                });
            }
            c.pop_many(&ins)?;
            c.push_ctrl(Kind::TryTable, ins, outs);
            c.open_region();
            c.regions[ri].handlers = handlers;
        }
        0x0c => {
            let l = r.u32()?;
            let types = Checker::label_types(c.label(l)?).to_vec();
            c.pop_many(&types)?;
            let at = c.ops.len();
            let t = c.target(l, Fixup::Op(at))?;
            c.emit(Op::Br(t));
            c.set_unreachable();
        }
        0x0d => {
            let l = r.u32()?;
            c.pop_expect(I32)?;
            let types = Checker::label_types(c.label(l)?).to_vec();
            c.pop_many(&types)?;
            c.push_many(&types);
            let at = c.ops.len();
            let t = c.target(l, Fixup::Op(at))?;
            c.emit(Op::BrIf(t));
        }
        0x0e => {
            let n = r.u32()? as usize;
            if n > r.bytes.len() {
                return err("unexpected end");
            }
            let mut labels = Vec::with_capacity(n.min(1024) + 1);
            for _ in 0..=n {
                labels.push(r.u32()?);
            }
            c.pop_expect(I32)?;
            let default = *labels.last().unwrap_or(&0);
            let arity = Checker::label_types(c.label(default)?).len();
            for &l in &labels[..n] {
                let types = Checker::label_types(c.label(l)?).to_vec();
                if types.len() != arity {
                    return err("type mismatch");
                }
                // Check this label's types against the operands without
                // consuming them (re-push what was popped).
                let mut popped = Vec::with_capacity(types.len());
                for t in types.iter().rev() {
                    popped.push(c.pop_expect(*t)?);
                }
                for t in popped.into_iter().rev() {
                    c.push_opd(t);
                }
            }
            let types = Checker::label_types(c.label(default)?).to_vec();
            c.pop_many(&types)?;
            let start = c.targets.len();
            for &l in &labels {
                let i = c.targets.len();
                let t = c.target(l, Fixup::Target(i))?;
                c.targets.push(t);
            }
            c.emit(Op::BrTable {
                start: start as u32,
                len: labels.len() as u32,
            });
            c.set_unreachable();
        }
        0x0f => {
            let results = c.ctrls[0].end.clone();
            c.pop_many(&results)?;
            c.emit(Op::Return);
            c.set_unreachable();
        }
        0x10 => {
            let f = r.u32()?;
            let ty = c.m.func_type(f).ok_or(WasmRtError("unknown function"))?;
            let (p, res) = (ty.params.clone(), ty.results.clone());
            c.pop_many(&p)?;
            c.push_many(&res);
            c.emit(Op::Call(f));
        }
        0x11 => {
            let ty = r.u32()?;
            let table = r.u32()?;
            if !c.m.val_sub(c.table_elem(table)?, ValType::FUNCREF) {
                return err("type mismatch");
            }
            let ft = c.func_type_at(ty)?;
            let (p, res) = (ft.params, ft.results);
            let at = c.table_at(table)?;
            c.pop_expect(at)?;
            c.pop_many(&p)?;
            c.push_many(&res);
            c.emit(Op::CallIndirect { ty, table });
        }
        0x12 => {
            let f = r.u32()?;
            let ty = c.m.func_type(f).ok_or(WasmRtError("unknown function"))?;
            let (p, res) = (ty.params.clone(), ty.results.clone());
            if !c.all_sub(&res, &c.ctrls[0].end) {
                return err("type mismatch");
            }
            c.pop_many(&p)?;
            c.features |= FEATURE_TAIL_CALL;
            c.emit(Op::ReturnCall(f));
            c.set_unreachable();
        }
        0x13 => {
            let ty = r.u32()?;
            let table = r.u32()?;
            if !c.m.val_sub(c.table_elem(table)?, ValType::FUNCREF) {
                return err("type mismatch");
            }
            let ft = c.func_type_at(ty)?;
            let (p, res) = (ft.params, ft.results);
            if !c.all_sub(&res, &c.ctrls[0].end) {
                return err("type mismatch");
            }
            let at = c.table_at(table)?;
            c.pop_expect(at)?;
            c.pop_many(&p)?;
            c.features |= FEATURE_TAIL_CALL;
            c.emit(Op::ReturnCallIndirect { ty, table });
            c.set_unreachable();
        }
        0x14 | 0x15 => {
            let ty = r.u32()?;
            let ft = c.func_type_at(ty)?;
            c.pop_expect(ValType::Ref(RefType::null(HeapType::DefFunc(ty))))?;
            c.pop_many(&ft.params)?;
            if op == 0x15 {
                if !c.all_sub(&ft.results, &c.ctrls[0].end) {
                    return err("type mismatch");
                }
                c.features |= FEATURE_TAIL_CALL;
                c.emit(Op::ReturnCallRef(ty));
                c.set_unreachable();
            } else {
                c.push_many(&ft.results);
                c.emit(Op::CallRef(ty));
            }
            c.features |= FEATURE_FUNC_REFS;
        }
        0xd4 => {
            let t = c.pop()?;
            match t {
                Some(ValType::Ref(rt)) => c.push(ValType::Ref(RefType::non_null(rt.heap))),
                Some(_) => return err("type mismatch"),
                None => c.push_opd(None),
            }
            c.features |= FEATURE_FUNC_REFS;
            c.emit(Op::RefAsNonNull);
        }
        0xd5 | 0xd6 => {
            let l = r.u32()?;
            let t = c.pop()?;
            let heap = match t {
                Some(ValType::Ref(rt)) => Some(rt.heap),
                Some(_) => return err("type mismatch"),
                None => None,
            };
            let mut types = Checker::label_types(c.label(l)?).to_vec();
            if op == 0xd6 {
                // br_on_non_null: the label takes the non-null reference last.
                let last = types.pop().ok_or(WasmRtError("type mismatch"))?;
                if let Some(h) = heap
                    && !c.m.val_sub(ValType::Ref(RefType::non_null(h)), last)
                {
                    return err("type mismatch");
                }
                if heap.is_none() && !last.is_ref() {
                    return err("type mismatch");
                }
            }
            c.pop_many(&types)?;
            c.push_many(&types);
            let at = c.ops.len();
            let tg = c.target(l, Fixup::Op(at))?;
            if op == 0xd5 {
                match heap {
                    Some(h) => c.push(ValType::Ref(RefType::non_null(h))),
                    None => c.push_opd(None),
                }
                c.emit(Op::BrOnNull(tg));
            } else {
                c.emit(Op::BrOnNonNull(tg));
            }
            c.features |= FEATURE_FUNC_REFS;
        }
        0x1a => {
            let t = c.pop()?;
            c.emit(if t == Some(ValType::V128) {
                Op::Drop2
            } else {
                Op::Drop
            });
        }
        0x1b => {
            c.pop_expect(I32)?;
            let t1 = c.pop()?;
            let t2 = c.pop()?;
            if t1.is_some_and(ValType::is_ref) || t2.is_some_and(ValType::is_ref) {
                return err("type mismatch");
            }
            if let (Some(a), Some(b)) = (t1, t2)
                && a != b
            {
                return err("type mismatch");
            }
            let t = t1.or(t2);
            c.push_opd(t);
            c.emit(if t == Some(ValType::V128) {
                Op::Select128
            } else {
                Op::Select
            });
        }
        0x1c => {
            let n = r.u32()?;
            if n != 1 {
                return err("invalid result arity");
            }
            let t = val_type(r, &module_kinds(c.m))?;
            c.pop_expect(I32)?;
            c.pop_expect(t)?;
            c.pop_expect(t)?;
            c.push(t);
            c.emit(if t == ValType::V128 {
                Op::Select128
            } else {
                Op::Select
            });
        }
        0x20..=0x22 => {
            let i = r.u32()?;
            let t = *c
                .locals
                .get(i as usize)
                .ok_or(WasmRtError("unknown local"))?;
            let at = c.local_slots[i as usize];
            let wide = t == ValType::V128;
            match op {
                0x20 => {
                    if !c.inited[i as usize] {
                        return err("uninitialized local");
                    }
                    c.push(t);
                    c.emit(if wide {
                        Op::LocalGet128(at)
                    } else {
                        Op::LocalGet(at)
                    });
                }
                0x21 => {
                    c.pop_expect(t)?;
                    c.init_local(i);
                    c.emit(if wide {
                        Op::LocalSet128(at)
                    } else {
                        Op::LocalSet(at)
                    });
                }
                _ => {
                    c.pop_expect(t)?;
                    c.init_local(i);
                    c.push(t);
                    c.emit(if wide {
                        Op::LocalTee128(at)
                    } else {
                        Op::LocalTee(at)
                    });
                }
            }
        }
        0x23 | 0x24 => {
            let i = r.u32()?;
            let g =
                *c.m.globals
                    .get(i as usize)
                    .ok_or(WasmRtError("unknown global"))?;
            let wide = g.ty == ValType::V128;
            if op == 0x23 {
                c.push(g.ty);
                c.emit(if wide {
                    Op::GlobalGet128(i)
                } else {
                    Op::GlobalGet(i)
                });
            } else {
                if !g.mutable {
                    return err("global is immutable");
                }
                c.pop_expect(g.ty)?;
                c.emit(if wide {
                    Op::GlobalSet128(i)
                } else {
                    Op::GlobalSet(i)
                });
            }
        }
        0x25 | 0x26 => {
            let t = r.u32()?;
            let et = c.table_elem(t)?;
            let at = c.table_at(t)?;
            if op == 0x25 {
                c.pop_expect(at)?;
                c.push(et);
                c.emit(Op::TableGet(t));
            } else {
                c.pop_expect(et)?;
                c.pop_expect(at)?;
                c.emit(Op::TableSet(t));
            }
        }
        0x28..=0x35 => {
            let (al, t) = load_info(op);
            let (mem, offset) = c.memarg(r, al)?;
            c.pop_expect(c.mem_at(mem))?;
            c.push(t);
            c.emit_mem(offset, |offset| Op::Load(MemArg { op, offset, mem }));
        }
        0x36..=0x3e => {
            let (al, t) = store_info(op);
            let (mem, offset) = c.memarg(r, al)?;
            c.pop_expect(t)?;
            c.pop_expect(c.mem_at(mem))?;
            c.emit_mem(offset, |offset| Op::Store(MemArg { op, offset, mem }));
        }
        0x3f | 0x40 => {
            let mem = c.mem_idx(r)?;
            let at = c.mem_at(mem);
            if op == 0x3f {
                c.push(at);
                c.emit(Op::MemorySize(mem));
            } else {
                c.pop_expect(at)?;
                c.push(at);
                c.emit(Op::MemoryGrow(mem));
            }
        }
        0x41 => {
            let v = r.i32()?;
            c.push(I32);
            c.emit(Op::Const(u64::from(v as u32)));
        }
        0x42 => {
            let v = r.i64()?;
            c.push(I64);
            c.emit(Op::Const(v as u64));
        }
        0x43 => {
            let v = r.f32_bits()?;
            c.push(F32);
            c.emit(Op::Const(u64::from(v)));
        }
        0x44 => {
            let v = r.f64_bits()?;
            c.push(F64);
            c.emit(Op::Const(v));
        }
        0x45..=0xc4 => {
            let (ins, out) = num_sig(op).ok_or(WasmRtError("illegal opcode"))?;
            c.pop_many(ins)?;
            c.push(out);
            c.emit(Op::Num(op));
        }
        0xd0 => {
            let h = heap_type(r, &module_kinds(c.m))?;
            c.push(ValType::Ref(RefType::null(h)));
            c.emit(Op::RefNull);
        }
        0xd1 => {
            match c.pop()? {
                Some(t) if !t.is_ref() => return err("type mismatch"),
                _ => {}
            }
            c.push(I32);
            c.emit(Op::RefIsNull);
        }
        0xd2 => {
            let f = r.u32()?;
            if f as usize >= c.m.funcs.len() {
                return err("unknown function");
            }
            if !c.refs.get(f as usize).copied().unwrap_or(false) {
                return err("undeclared function reference");
            }
            let t = c.m.funcs[f as usize];
            c.push(ValType::Ref(RefType::non_null(HeapType::DefFunc(t))));
            c.emit(Op::RefFunc(f));
        }
        0xfc => {
            let sub = r.u32()?;
            c.note(op, sub);
            match sub {
                0..=7 => {
                    let (inp, out) = match sub {
                        0 | 1 => (F32, I32),
                        2 | 3 => (F64, I32),
                        4 | 5 => (F32, I64),
                        _ => (F64, I64),
                    };
                    c.pop_expect(inp)?;
                    c.push(out);
                    c.emit(Op::TruncSat(sub as u8));
                }
                8 => {
                    let d = r.u32()?;
                    let mem = c.mem_idx(r)?;
                    c.need_data(d)?;
                    c.pop_many(&[c.mem_at(mem), I32, I32])?;
                    c.emit(Op::MemoryInit { data: d, mem });
                }
                9 => {
                    let d = r.u32()?;
                    c.need_data(d)?;
                    c.emit(Op::DataDrop(d));
                }
                10 => {
                    let dst = c.mem_idx(r)?;
                    let src = c.mem_idx(r)?;
                    // (The count has the narrower address type.)
                    let (da, sa) = (c.mem_at(dst), c.mem_at(src));
                    let n = if da == I64 && sa == I64 { I64 } else { I32 };
                    c.pop_many(&[da, sa, n])?;
                    c.emit(Op::MemoryCopy { dst, src });
                }
                11 => {
                    let mem = c.mem_idx(r)?;
                    let at = c.mem_at(mem);
                    c.pop_many(&[at, I32, at])?;
                    c.emit(Op::MemoryFill(mem));
                }
                12 => {
                    let elem = r.u32()?;
                    let table = r.u32()?;
                    let tt = c.table_elem(table)?;
                    let et = c.elem_type(elem)?;
                    if !c.m.val_sub(et, tt) {
                        return err("type mismatch");
                    }
                    let at = c.table_at(table)?;
                    c.pop_many(&[at, I32, I32])?;
                    c.emit(Op::TableInit { table, elem });
                }
                13 => {
                    let e = r.u32()?;
                    c.elem_type(e)?;
                    c.emit(Op::ElemDrop(e));
                }
                14 => {
                    let dst = r.u32()?;
                    let src = r.u32()?;
                    let dt = c.table_elem(dst)?;
                    let st = c.table_elem(src)?;
                    if !c.m.val_sub(st, dt) {
                        return err("type mismatch");
                    }
                    let (da, sa) = (c.table_at(dst)?, c.table_at(src)?);
                    let n = if da == I64 && sa == I64 { I64 } else { I32 };
                    c.pop_many(&[da, sa, n])?;
                    c.emit(Op::TableCopy { dst, src });
                }
                15 => {
                    let t = r.u32()?;
                    let et = c.table_elem(t)?;
                    let at = c.table_at(t)?;
                    c.pop_expect(at)?;
                    c.pop_expect(et)?;
                    c.push(at);
                    c.emit(Op::TableGrow(t));
                }
                16 => {
                    let t = r.u32()?;
                    let at = c.table_at(t)?;
                    c.push(at);
                    c.emit(Op::TableSize(t));
                }
                17 => {
                    let t = r.u32()?;
                    let et = c.table_elem(t)?;
                    let at = c.table_at(t)?;
                    c.pop_expect(at)?;
                    c.pop_expect(et)?;
                    c.pop_expect(at)?;
                    c.emit(Op::TableFill(t));
                }
                _ => return err("illegal opcode"),
            }
        }
        0xfd => simd_step(c, r)?,
        0xfb => gc_step(c, r)?,
        0xd3 => {
            let eq = ValType::Ref(RefType::null(HeapType::Eq));
            c.pop_many(&[eq, eq])?;
            c.push(I32);
            c.features |= FEATURE_GC;
            c.emit(Op::RefEq);
        }
        0xfe => atomic_step(c, r)?,
        _ => return err("illegal opcode"),
    }
    Ok(())
}

/// The struct type `t`'s fields.
fn struct_fields(m: &Module, t: u32) -> Result<Vec<FieldType>, WasmRtError> {
    match m.defs.get(t as usize).map(|d| &d.comp) {
        Some(CompType::Struct(fs)) => Ok(fs.clone()),
        Some(_) => err("type mismatch"),
        None => err("unknown type"),
    }
}

/// The array type `t`'s element.
fn array_field(m: &Module, t: u32) -> Result<FieldType, WasmRtError> {
    match m.defs.get(t as usize).map(|d| &d.comp) {
        Some(CompType::Array(f)) => Ok(*f),
        Some(_) => err("type mismatch"),
        None => err("unknown type"),
    }
}

/// `(ref null? $t)`.
fn def_ref(m: &Module, t: u32, nullable: bool) -> ValType {
    let heap = m
        .defs
        .get(t as usize)
        .map_or(HeapType::DefFunc(t), |d| d.heap(t));
    ValType::Ref(RefType { nullable, heap })
}

/// Validates and lowers one `0xfb`-prefixed (GC) instruction.
#[allow(clippy::too_many_lines)]
fn gc_step(c: &mut Checker, r: &mut Reader) -> Result<(), WasmRtError> {
    c.features |= FEATURE_GC;
    let sub = r.u32()?;
    let m = c.m;
    match sub {
        0 | 1 => {
            let t = r.u32()?;
            let fs = struct_fields(m, t)?;
            if sub == 0 {
                let ts: Vec<ValType> = fs.iter().map(|f| f.storage.unpacked()).collect();
                c.pop_many(&ts)?;
                c.emit(Op::StructNew(t));
            } else {
                if fs.iter().any(|f| !f.storage.unpacked().defaultable()) {
                    return err("type mismatch");
                }
                c.emit(Op::StructNewDefault(t));
            }
            c.push(def_ref(m, t, false));
        }
        2..=4 => {
            let t = r.u32()?;
            let i = r.u32()?;
            let fs = struct_fields(m, t)?;
            let f = *fs.get(i as usize).ok_or(WasmRtError("unknown field"))?;
            let packed = !matches!(f.storage, StorageType::Val(_));
            if packed != (sub != 2) {
                return err("type mismatch");
            }
            c.pop_expect(def_ref(m, t, true))?;
            c.push(f.storage.unpacked());
            c.emit(Op::StructGet {
                ty: t,
                field: i,
                signed: sub == 3,
            });
        }
        5 => {
            let t = r.u32()?;
            let i = r.u32()?;
            let fs = struct_fields(m, t)?;
            let f = *fs.get(i as usize).ok_or(WasmRtError("unknown field"))?;
            if !f.mutable {
                return err("field is immutable");
            }
            c.pop_expect(f.storage.unpacked())?;
            c.pop_expect(def_ref(m, t, true))?;
            c.emit(Op::StructSet { ty: t, field: i });
        }
        6..=10 => {
            let t = r.u32()?;
            let f = array_field(m, t)?;
            let et = f.storage.unpacked();
            match sub {
                6 => {
                    c.pop_many(&[et, I32])?;
                    c.emit(Op::ArrayNew(t));
                }
                7 => {
                    if !et.defaultable() {
                        return err("type mismatch");
                    }
                    c.pop_expect(I32)?;
                    c.emit(Op::ArrayNewDefault(t));
                }
                8 => {
                    let n = r.u32()?;
                    for _ in 0..n {
                        c.pop_expect(et)?;
                    }
                    c.emit(Op::ArrayNewFixed { ty: t, n });
                }
                9 => {
                    let d = r.u32()?;
                    if et.is_ref() {
                        return err("array type is not numeric or vector");
                    }
                    c.need_data(d)?;
                    c.pop_many(&[I32, I32])?;
                    c.emit(Op::ArrayNewData { ty: t, seg: d });
                }
                _ => {
                    let e = r.u32()?;
                    let st = c.elem_type(e)?;
                    if !m.val_sub(st, et) {
                        return err("type mismatch");
                    }
                    c.pop_many(&[I32, I32])?;
                    c.emit(Op::ArrayNewElem { ty: t, seg: e });
                }
            }
            c.push(def_ref(m, t, false));
        }
        11..=13 => {
            let t = r.u32()?;
            let f = array_field(m, t)?;
            let packed = !matches!(f.storage, StorageType::Val(_));
            if packed != (sub != 11) {
                return err("type mismatch");
            }
            c.pop_many(&[def_ref(m, t, true), I32])?;
            c.push(f.storage.unpacked());
            c.emit(Op::ArrayGet {
                ty: t,
                signed: sub == 12,
            });
        }
        14 => {
            let t = r.u32()?;
            let f = array_field(m, t)?;
            if !f.mutable {
                return err("array is immutable");
            }
            c.pop_many(&[def_ref(m, t, true), I32, f.storage.unpacked()])?;
            c.emit(Op::ArraySet(t));
        }
        15 => {
            c.pop_expect(ValType::Ref(RefType::null(HeapType::Array)))?;
            c.push(I32);
            c.emit(Op::ArrayLen);
        }
        16 => {
            let t = r.u32()?;
            let f = array_field(m, t)?;
            if !f.mutable {
                return err("array is immutable");
            }
            c.pop_many(&[def_ref(m, t, true), I32, f.storage.unpacked(), I32])?;
            c.emit(Op::ArrayFill(t));
        }
        17 => {
            let t1 = r.u32()?;
            let t2 = r.u32()?;
            let f1 = array_field(m, t1)?;
            let f2 = array_field(m, t2)?;
            if !f1.mutable {
                return err("array is immutable");
            }
            let ok = match (f2.storage, f1.storage) {
                (StorageType::Val(a), StorageType::Val(b)) => m.val_sub(a, b),
                (a, b) => a == b,
            };
            if !ok {
                return err("array types do not match");
            }
            c.pop_many(&[def_ref(m, t1, true), I32, def_ref(m, t2, true), I32, I32])?;
            c.emit(Op::ArrayCopy { dst: t1, src: t2 });
        }
        18 | 19 => {
            let t = r.u32()?;
            let x = r.u32()?;
            let f = array_field(m, t)?;
            if !f.mutable {
                return err("array is immutable");
            }
            let et = f.storage.unpacked();
            if sub == 18 {
                if et.is_ref() {
                    return err("array type is not numeric or vector");
                }
                c.need_data(x)?;
            } else {
                let st = c.elem_type(x)?;
                if !m.val_sub(st, et) {
                    return err("type mismatch");
                }
            }
            c.pop_many(&[def_ref(m, t, true), I32, I32, I32])?;
            c.emit(if sub == 18 {
                Op::ArrayInitData { ty: t, seg: x }
            } else {
                Op::ArrayInitElem { ty: t, seg: x }
            });
        }
        20..=23 => {
            let h = heap_type(r, &module_kinds(m))?;
            let rt = RefType {
                nullable: sub & 1 == 1,
                heap: h,
            };
            c.pop_expect(ValType::Ref(RefType::null(h.top())))?;
            if sub < 22 {
                c.push(I32);
                c.emit(Op::RefTest(rt));
            } else {
                c.push(ValType::Ref(rt));
                c.emit(Op::RefCast(rt));
            }
        }
        24 | 25 => {
            let flags = r.byte()?;
            if flags > 3 {
                return err("malformed cast flags");
            }
            let l = r.u32()?;
            let h1 = heap_type(r, &module_kinds(m))?;
            let h2 = heap_type(r, &module_kinds(m))?;
            let rt1 = RefType {
                nullable: flags & 1 != 0,
                heap: h1,
            };
            let rt2 = RefType {
                nullable: flags & 2 != 0,
                heap: h2,
            };
            if !m.val_sub(ValType::Ref(rt2), ValType::Ref(rt1)) {
                return err("type mismatch");
            }
            // rt1 \ rt2: what fails a cast to rt2.
            let diff = RefType {
                nullable: rt1.nullable && !rt2.nullable,
                heap: h1,
            };
            let (to_label, fall) = if sub == 24 { (rt2, diff) } else { (diff, rt2) };
            let mut types = Checker::label_types(c.label(l)?).to_vec();
            let last = types.pop().ok_or(WasmRtError("type mismatch"))?;
            if !m.val_sub(ValType::Ref(to_label), last) {
                return err("type mismatch");
            }
            c.pop_expect(ValType::Ref(rt1))?;
            c.pop_many(&types)?;
            c.push_many(&types);
            let at = c.ops.len();
            let tg = c.target(l, Fixup::Cast(c.casts.len()))?;
            let _ = at;
            c.casts.push(super::CastBr {
                target: tg,
                ty: rt2,
                on_fail: sub == 25,
            });
            c.emit(Op::BrOnCast((c.casts.len() - 1) as u32));
            c.push(ValType::Ref(fall));
        }
        26 | 27 => {
            let (from, to) = if sub == 26 {
                (HeapType::Extern, HeapType::Any)
            } else {
                (HeapType::Any, HeapType::Extern)
            };
            let t = c.pop()?;
            let nullable = match t {
                Some(ValType::Ref(rt)) if rt.heap.family() == from.family() => rt.nullable,
                Some(_) => return err("type mismatch"),
                None => false,
            };
            c.push(ValType::Ref(RefType { nullable, heap: to }));
            c.emit(if sub == 26 {
                Op::AnyConvertExtern
            } else {
                Op::ExternConvertAny
            });
        }
        28 => {
            c.pop_expect(I32)?;
            c.push(ValType::Ref(RefType::non_null(HeapType::I31)));
            c.emit(Op::RefI31);
        }
        29 | 30 => {
            c.pop_expect(ValType::Ref(RefType::null(HeapType::I31)))?;
            c.push(I32);
            c.emit(Op::I31Get(sub == 29));
        }
        _ => return err("illegal opcode"),
    }
    Ok(())
}

/// `(log2 natural alignment, value type)` of the atomic access with `0xfe`
/// sub-opcode `sub` (`0x00..=0x02`, `0x10..=0x4e`).
fn atomic_info(sub: u32) -> Option<(u32, ValType)> {
    Some(match sub {
        0 | 1 => (2, I32),
        2 => (3, I64),
        0x10..=0x4e => [
            (2, I32),
            (3, I64),
            (0, I32),
            (1, I32),
            (0, I64),
            (1, I64),
            (2, I64),
        ][((sub - 0x10) % 7) as usize],
        _ => return None,
    })
}

/// Validates and lowers one `0xfe`-prefixed (threads) instruction.
fn atomic_step(c: &mut Checker, r: &mut Reader) -> Result<(), WasmRtError> {
    c.features |= FEATURE_THREADS;
    let sub = r.u32()?;
    if sub == 3 {
        // `atomic.fence`: every access is sequentially consistent here.
        return Checker::zero_byte(r);
    }
    let (natural, t) = atomic_info(sub).ok_or(WasmRtError("illegal opcode"))?;
    let (align, mem, offset) = c.memarg_raw(r)?;
    if align != natural {
        return err("atomic alignment must be natural");
    }
    let at = c.mem_at(mem);
    match sub {
        0 => {
            c.pop_many(&[at, I32])?;
            c.push(I32);
        }
        1 | 2 => {
            c.pop_many(&[at, t, I64])?;
            c.push(I32);
        }
        0x10..=0x16 => {
            c.pop_expect(at)?;
            c.push(t);
        }
        0x17..=0x1d => c.pop_many(&[at, t])?,
        0x48..=0x4e => {
            c.pop_many(&[at, t, t])?;
            c.push(t);
        }
        _ => {
            c.pop_many(&[at, t])?;
            c.push(t);
        }
    }
    c.emit_mem(offset, |offset| {
        Op::Atomic(MemArg {
            op: sub as u8,
            offset,
            mem,
        })
    });
    Ok(())
}

/// Validates and lowers one `0xfd`-prefixed (SIMD) instruction.
fn simd_step(c: &mut Checker, r: &mut Reader) -> Result<(), WasmRtError> {
    use ValType::V128;
    c.features |= FEATURE_SIMD;
    let sub = r.u32()?;
    if let Some((ins, out)) = simd::sig(sub) {
        if sub >= simd::RELAXED_FIRST {
            c.features |= FEATURE_RELAXED_SIMD;
        }
        c.pop_many(ins)?;
        c.push(out);
        c.emit(Op::Simd(sub as u16));
        return Ok(());
    }
    match sub {
        12 => {
            let v = r.v128()?;
            c.push(V128);
            c.v128s.push(v);
            c.emit(Op::V128Const((c.v128s.len() - 1) as u32));
        }
        13 => {
            let v = r.v128()?;
            if v.to_le_bytes().iter().any(|l| *l >= 32) {
                return err("invalid lane index");
            }
            c.pop_many(&[V128, V128])?;
            c.push(V128);
            c.v128s.push(v);
            c.emit(Op::Shuffle((c.v128s.len() - 1) as u32));
        }
        21..=34 => {
            let lane = r.byte()?;
            let n = simd::lane_count(sub).ok_or(WasmRtError("illegal opcode"))?;
            if lane >= n {
                return err("invalid lane index");
            }
            let scalar = match sub {
                21..=28 => I32,
                29 | 30 => I64,
                31 | 32 => F32,
                _ => F64,
            };
            if matches!(sub, 21 | 22 | 24 | 25 | 27 | 29 | 31 | 33) {
                c.pop_expect(V128)?;
                c.push(scalar);
            } else {
                c.pop_many(&[V128, scalar])?;
                c.push(V128);
            }
            c.emit(Op::SimdLane {
                op: sub as u8,
                lane,
            });
        }
        0..=11 | 84..=93 => {
            let (natural, _) = simd::mem_info(sub).ok_or(WasmRtError("illegal opcode"))?;
            let (mem, offset) = c.memarg(r, natural)?;
            let mut lane = 0;
            if (84..=91).contains(&sub) {
                lane = r.byte()?;
                let n = simd::lane_count(sub).ok_or(WasmRtError("illegal opcode"))?;
                if lane >= n {
                    return err("invalid lane index");
                }
            }
            let at = c.mem_at(mem);
            match sub {
                11 => c.pop_many(&[at, V128])?,
                84..=87 => {
                    c.pop_many(&[at, V128])?;
                    c.push(V128);
                }
                88..=91 => c.pop_many(&[at, V128])?,
                _ => {
                    c.pop_expect(at)?;
                    c.push(V128);
                }
            }
            c.emit_mem(offset, |offset| Op::SimdMem {
                op: sub as u8,
                lane,
                offset,
                mem,
            });
        }
        _ => return err("illegal opcode"),
    }
    Ok(())
}
