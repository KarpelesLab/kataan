//! The single-module [`Instance`] façade over a private [`Store`]: what the JS
//! `WebAssembly` builtin and the engine's own tests use. The instance's
//! functions occupy store addresses `0..n` in module index order (imports are
//! host functions), so a `funcref` value equals the module function index.

use super::exec::{Extern, InstantiateError, Store};
use super::{GlobalType, ImportDesc, ImportHost, Module, PAGE_SIZE, Val, ValType, WasmRtError};
use alloc::vec::Vec;

/// A host function backing an `import` — receives the WASM call's arguments and
/// returns its results.
pub type HostFunc = alloc::boxed::Box<dyn Fn(&[Val]) -> Result<Vec<Val>, WasmRtError>>;

/// A snapshot of an instance's mutable state (linear memory, globals, tables,
/// dropped segments), carried across separate calls so a JS
/// `WebAssembly.Instance` keeps persistent state. Owned (no module borrow).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct InstanceState {
    /// linear memory bytes
    pub mem: Vec<u8>,
    /// global values, in index order
    pub globals: Vec<Val>,
    /// per-data-segment dropped flags
    pub dropped: Vec<bool>,
    /// table element contents, in table-index order
    pub tables: Vec<Vec<Val>>,
    /// per-element-segment dropped flags
    pub elem_dropped: Vec<bool>,
}

/// An instantiated module: the module plus its private store and the host
/// functions bound to its function imports.
pub struct Instance<'m> {
    module: &'m Module,
    store: Store<&'m Module>,
    host_funcs: Vec<HostFunc>,
}

fn link_err(e: InstantiateError) -> WasmRtError {
    e.error().clone()
}

impl<'m> Instance<'m> {
    /// Instantiates `module` with no imports.
    ///
    /// # Errors
    /// An out-of-bounds segment, a trapping start function, or a module that
    /// declares imports.
    pub fn new(module: &'m Module) -> Result<Self, WasmRtError> {
        Self::with_imports(module, Vec::new())
    }

    /// Instantiates `module`, binding `host_funcs` to its function imports (in
    /// declaration order — see [`Module::import_names`]).
    ///
    /// # Errors
    /// `"import count mismatch"`, or as [`new`](Self::new).
    pub fn with_imports(
        module: &'m Module,
        host_funcs: Vec<HostFunc>,
    ) -> Result<Self, WasmRtError> {
        Self::instantiate(module, host_funcs, Vec::new())
    }

    /// Instantiates `module` binding function imports and global imports (the
    /// values for the module's imported globals, in declaration order).
    ///
    /// # Errors
    /// `"import count mismatch"`, or as [`new`](Self::new).
    pub fn instantiate(
        module: &'m Module,
        host_funcs: Vec<HostFunc>,
        import_globals: Vec<Val>,
    ) -> Result<Self, WasmRtError> {
        Self::instantiate_full(module, host_funcs, import_globals, None)
    }

    /// Instantiates `module` binding function imports, global imports, and an
    /// optional imported linear memory (required iff the module imports one).
    /// Imported tables are satisfied with fresh null-filled tables.
    ///
    /// # Errors
    /// `"import count mismatch"`, or as [`new`](Self::new).
    pub fn instantiate_full(
        module: &'m Module,
        host_funcs: Vec<HostFunc>,
        import_globals: Vec<Val>,
        import_memory: Option<Vec<u8>>,
    ) -> Result<Self, WasmRtError> {
        if host_funcs.len() != module.n_func_imports
            || import_globals.len() != module.n_global_imports
            || module.imports_memory() != import_memory.is_some()
        {
            return Err(WasmRtError("import count mismatch"));
        }
        let mut inst = Self {
            module,
            store: Store::new(module.limits),
            host_funcs,
        };
        let mut mem = import_memory;
        let mut globals = import_globals.into_iter();
        let imports = inst.alloc_imports(&mut |desc| match desc {
            ImportDesc::Memory(mt) => {
                let mut bytes = mem.take().unwrap_or_default();
                let want = mt.min as usize * PAGE_SIZE;
                if bytes.len() < want {
                    bytes.resize(want, 0);
                }
                Some(ImportVal::Memory(bytes))
            }
            ImportDesc::Global(_) => globals.next().map(ImportVal::Global),
            _ => None,
        })?;
        inst.finish(&imports, None)?;
        Ok(inst)
    }

    /// Instantiates `module` whose function imports dispatch through an
    /// [`ImportHost`] supplied per call (e.g. one that calls JS).
    ///
    /// # Errors
    /// If the module imports a global or memory, or as [`new`](Self::new).
    pub fn with_host_imports(module: &'m Module) -> Result<Self, WasmRtError> {
        Self::with_host_imports_and_globals(module, Vec::new())
    }

    /// Like [`with_host_imports`](Self::with_host_imports), also seeding the
    /// module's imported globals (in [`Module::global_import_names`] order).
    ///
    /// # Errors
    /// If the module imports memory, the global count doesn't match, or as
    /// [`new`](Self::new).
    pub fn with_host_imports_and_globals(
        module: &'m Module,
        import_globals: Vec<Val>,
    ) -> Result<Self, WasmRtError> {
        if module.imports_memory() {
            return Err(WasmRtError(
                "unsupported import kind for host instantiation",
            ));
        }
        if import_globals.len() != module.n_global_imports {
            return Err(WasmRtError("import count mismatch"));
        }
        let mut inst = Self {
            module,
            store: Store::new(module.limits),
            host_funcs: Vec::new(),
        };
        let mut globals = import_globals.into_iter();
        let imports = inst.alloc_imports(&mut |desc| match desc {
            ImportDesc::Global(_) => globals.next().map(ImportVal::Global),
            _ => None,
        })?;
        // The start function runs with no host (an import call from it errors).
        let mut none = |_i: usize, _a: &[Val]| Err(WasmRtError("missing host function for import"));
        inst.finish(&imports, Some(&mut none))?;
        Ok(inst)
    }

    /// A throwaway instance whose function imports all error when called (and
    /// whose other imports are fresh defaults) — for [`Module::call`].
    pub(crate) fn with_stub_imports(module: &'m Module) -> Result<Self, WasmRtError> {
        let mut inst = Self {
            module,
            store: Store::new(module.limits),
            host_funcs: Vec::new(),
        };
        let imports = inst.alloc_imports(&mut |_| None)?;
        let mut none = |_i: usize, _a: &[Val]| Err(WasmRtError("missing host function for import"));
        inst.finish(&imports, Some(&mut none))?;
        Ok(inst)
    }

    /// Allocates one store entity per import (host functions get the import
    /// index as their id). `supply` may provide a memory's bytes or a global's
    /// value; otherwise a default is created.
    fn alloc_imports(
        &mut self,
        supply: &mut dyn FnMut(&ImportDesc) -> Option<ImportVal>,
    ) -> Result<Vec<Extern>, WasmRtError> {
        let mut out = Vec::with_capacity(self.module.imports.len());
        let mut fi = 0u32;
        for imp in &self.module.imports {
            let given = supply(&imp.desc);
            out.push(match &imp.desc {
                ImportDesc::Func(t) => {
                    let ty = self.module.types[*t as usize].clone();
                    let a = self.store.alloc_host_func(ty, fi);
                    fi += 1;
                    Extern::Func(a)
                }
                ImportDesc::Table(tt) => {
                    Extern::Table(self.store.alloc_table(tt, Val::default_of(tt.elem))?)
                }
                // A stand-in tag of the declared type.
                ImportDesc::Tag(t) => {
                    let ty = self.module.types[*t as usize].clone();
                    Extern::Tag(self.store.alloc_tag(ty)?)
                }
                ImportDesc::Memory(mt) => match given {
                    Some(ImportVal::Memory(bytes)) => {
                        Extern::Memory(self.store.alloc_memory_from(bytes, mt.max))
                    }
                    _ => Extern::Memory(self.store.alloc_memory(*mt)?),
                },
                ImportDesc::Global(gt) => {
                    let v = match given {
                        Some(ImportVal::Global(v)) => coerce(v, gt.ty),
                        _ => Val::default_of(gt.ty),
                    };
                    let gt = GlobalType {
                        ty: gt.ty,
                        mutable: gt.mutable,
                    };
                    Extern::Global(self.store.alloc_global(gt, v)?)
                }
            });
        }
        Ok(out)
    }

    /// Instantiates over the allocated imports; the start function's imports
    /// dispatch through `host`, or the bound `host_funcs` when `None`.
    fn finish(&mut self, imports: &[Extern], host: Option<ImportHost>) -> Result<(), WasmRtError> {
        let Instance {
            module,
            store,
            host_funcs,
        } = self;
        match host {
            Some(h) => store.instantiate(module, imports, h).map_err(link_err)?,
            None => {
                let mut h = |i: usize, a: &[Val]| {
                    host_funcs
                        .get(i)
                        .ok_or(WasmRtError("missing host function for import"))?(
                        a
                    )
                };
                store
                    .instantiate(module, imports, &mut h)
                    .map_err(link_err)?
            }
        };
        Ok(())
    }

    fn addr(&self, index: u32) -> Result<u32, WasmRtError> {
        self.store
            .instance_func(0, index)
            .ok_or(WasmRtError("no such function"))
    }

    /// Calls function `index` with `args` over this instance's persistent state,
    /// dispatching imports to the bound host functions.
    ///
    /// # Errors
    /// A type mismatch, a missing function, or a trap.
    pub fn call(&mut self, index: u32, args: &[Val]) -> Result<Vec<Val>, WasmRtError> {
        let addr = self.addr(index)?;
        let Instance {
            store, host_funcs, ..
        } = self;
        let mut host = |i: usize, a: &[Val]| {
            host_funcs
                .get(i)
                .ok_or(WasmRtError("missing host function for import"))?(a)
        };
        let args = coerce_args(store, addr, args);
        store.invoke(addr, &args, &mut host)
    }

    /// Calls function `index`, dispatching imported functions through `host`.
    ///
    /// # Errors
    /// As [`call`](Self::call).
    pub fn call_with_host(
        &mut self,
        index: u32,
        args: &[Val],
        host: ImportHost,
    ) -> Result<Vec<Val>, WasmRtError> {
        let addr = self.addr(index)?;
        let args = coerce_args(&self.store, addr, args);
        self.store.invoke(addr, &args, host)
    }

    /// Resolves an exported function by name and calls it through `host`.
    ///
    /// # Errors
    /// `"no such export"`, else as [`call`](Self::call).
    pub fn call_export_with_host(
        &mut self,
        name: &str,
        args: &[Val],
        host: ImportHost,
    ) -> Result<Vec<Val>, WasmRtError> {
        let idx = self
            .module
            .export(name)
            .ok_or(WasmRtError("no such export"))?;
        self.call_with_host(idx, args, host)
    }

    /// Resolves an exported function by name and calls it.
    ///
    /// # Errors
    /// `"no such export"`, else as [`call`](Self::call).
    pub fn call_export(&mut self, name: &str, args: &[Val]) -> Result<Vec<Val>, WasmRtError> {
        let idx = self
            .module
            .export(name)
            .ok_or(WasmRtError("no such export"))?;
        self.call(idx, args)
    }

    /// The current value of global `index`.
    #[must_use]
    pub fn global_value(&self, index: u32) -> Option<Val> {
        let a = self.store.instance_global(0, index)?;
        self.store.global(a).map(|(_, v)| v)
    }

    /// The current element count of table `index`.
    #[must_use]
    pub fn table_size(&self, index: u32) -> Option<usize> {
        let a = self.store.instance_table(0, index)?;
        self.store.table_info(a).map(|(_, n, _)| n as usize)
    }

    /// The element at `slot` in table `index`.
    #[must_use]
    pub fn table_get(&self, index: u32, slot: usize) -> Option<Val> {
        let a = self.store.instance_table(0, index)?;
        self.store.table_get(a, u32::try_from(slot).ok()?)
    }

    /// Sets `slot` of table `index` to `v`.
    ///
    /// # Errors
    /// Out-of-range indices or a mistyped value.
    pub fn table_set(&mut self, index: u32, slot: usize, v: Val) -> Result<(), WasmRtError> {
        let a = self
            .store
            .instance_table(0, index)
            .ok_or(WasmRtError("bad table index"))?;
        let slot = u32::try_from(slot).map_err(|_| WasmRtError("out of bounds table access"))?;
        self.store.table_set(a, slot, v)
    }

    /// Grows table `index` by `delta` elements set to `init`, returning the
    /// prior size or `-1`.
    #[must_use]
    pub fn table_grow(&mut self, index: u32, delta: usize, init: Val) -> i32 {
        let Some(a) = self.store.instance_table(0, index) else {
            return -1;
        };
        let Ok(delta) = u32::try_from(delta) else {
            return -1;
        };
        self.store
            .grow_table(a, delta, init)
            .map_or(-1, |o| o as i32)
    }

    fn mem_addr(&self) -> Option<u32> {
        self.store.instance_memory(0, 0)
    }

    /// Snapshots the instance's mutable state.
    #[must_use]
    pub fn export_state(&self) -> InstanceState {
        let m = self.module;
        InstanceState {
            mem: self.memory().to_vec(),
            globals: (0..m.globals.len() as u32)
                .filter_map(|i| self.global_value(i))
                .collect(),
            dropped: (0..m.datas.len())
                .map(|i| self.store.data_dropped(0, i))
                .collect(),
            tables: (0..m.tables.len() as u32)
                .map(|t| {
                    (0..self.table_size(t).unwrap_or(0))
                        .filter_map(|i| self.table_get(t, i))
                        .collect()
                })
                .collect(),
            elem_dropped: (0..m.elems.len())
                .map(|i| {
                    let a = self.store.instances[0].elems[i];
                    self.store.elems[a as usize].items.is_empty()
                })
                .collect(),
        }
    }

    /// Consumes the instance, returning its state (memory moved, not copied).
    #[must_use]
    pub fn into_state(mut self) -> InstanceState {
        let mem = match self.mem_addr() {
            Some(a) => self
                .store
                .memory_mut(a)
                .map(core::mem::take)
                .unwrap_or_default(),
            None => Vec::new(),
        };
        let mut s = self.export_state();
        s.mem = mem;
        s
    }

    /// The current page count of the instance's linear memory.
    #[must_use]
    pub fn memory_pages(&self) -> usize {
        self.memory().len() / PAGE_SIZE
    }

    /// Overwrites the instance's mutable state with a previously exported
    /// snapshot of the same module.
    pub fn import_state(&mut self, state: &InstanceState) {
        if let Some(a) = self.mem_addr()
            && let Some(m) = self.store.memory_mut(a)
        {
            m.clone_from(&state.mem);
        }
        for (i, v) in state.globals.iter().enumerate() {
            if let Some(a) = self.store.instance_global(0, i as u32) {
                let _ = self.store.set_global(a, *v);
            }
        }
        for (i, dropped) in state.dropped.iter().enumerate() {
            if *dropped && let Some(a) = self.store.instances[0].datas.get(i) {
                self.store.datas[*a as usize] = Vec::new();
            }
        }
        for (t, elems) in state.tables.iter().enumerate() {
            if let Some(a) = self.store.instance_table(0, t as u32) {
                let tb = &mut self.store.tables[a as usize];
                tb.elems = elems.iter().map(|v| v.to_slot()).collect();
            }
        }
        for (i, dropped) in state.elem_dropped.iter().enumerate() {
            if *dropped && let Some(a) = self.store.instances[0].elems.get(i) {
                self.store.elems[*a as usize].items = Vec::new();
            }
        }
    }

    /// Calls an exported function with JS values, marshaling each argument to
    /// the parameter's WASM type and each result back to a JS number.
    ///
    /// # Errors
    /// `"no such export"`, `"argument count mismatch"`, `"argument not
    /// coercible to wasm value"`, else as [`call`](Self::call).
    pub fn call_export_js(
        &mut self,
        name: &str,
        js_args: &[crate::nanbox::NanBox],
    ) -> Result<Vec<crate::nanbox::NanBox>, WasmRtError> {
        let idx = self
            .module
            .export(name)
            .ok_or(WasmRtError("no such export"))?;
        let params: Vec<ValType> = {
            let ty = self
                .module
                .func_type(idx)
                .ok_or(WasmRtError("no such function"))?;
            if js_args.len() != ty.params.len() {
                return Err(WasmRtError("argument count mismatch"));
            }
            ty.params.clone()
        };
        let args: Vec<Val> = params
            .iter()
            .zip(js_args)
            .map(|(t, v)| {
                Val::from_nanbox(*v, *t).ok_or(WasmRtError("argument not coercible to wasm value"))
            })
            .collect::<Result<_, _>>()?;
        let results = self.call(idx, &args)?;
        Ok(results.into_iter().map(Val::to_nanbox).collect())
    }

    /// The instance's linear memory.
    #[must_use]
    pub fn memory(&self) -> &[u8] {
        self.mem_addr()
            .and_then(|a| self.store.memory(a))
            .unwrap_or(&[])
    }

    /// The instance's linear memory, mutable.
    #[must_use]
    pub fn memory_mut(&mut self) -> &mut [u8] {
        match self.mem_addr() {
            Some(a) => self
                .store
                .memory_mut(a)
                .map_or(&mut [][..], |m| m.as_mut_slice()),
            None => &mut [],
        }
    }

    /// Replaces the instance's linear memory wholesale with `bytes`.
    pub fn set_memory(&mut self, bytes: Vec<u8>) {
        if let Some(a) = self.mem_addr()
            && let Some(m) = self.store.memory_mut(a)
        {
            *m = bytes;
        }
    }

    /// Reads `len` bytes of linear memory at `offset`.
    #[must_use]
    pub fn read_memory(&self, offset: usize, len: usize) -> Option<&[u8]> {
        self.memory().get(offset..offset.checked_add(len)?)
    }

    /// Writes `bytes` into linear memory at `offset`.
    ///
    /// # Errors
    /// `"out of bounds memory access"` if the range doesn't fit.
    pub fn write_memory(&mut self, offset: usize, bytes: &[u8]) -> Result<(), WasmRtError> {
        let mem = self.memory_mut();
        let end = offset
            .checked_add(bytes.len())
            .filter(|e| *e <= mem.len())
            .ok_or(WasmRtError("out of bounds memory access"))?;
        mem[offset..end].copy_from_slice(bytes);
        Ok(())
    }
}

/// A host-supplied import value for [`Instance::alloc_imports`].
enum ImportVal {
    Memory(Vec<u8>),
    Global(Val),
}

/// Converts a host-supplied value to type `t` where the numeric kinds differ
/// (a host may hand an `F64` for an `f32` global, etc.).
fn coerce(v: Val, t: ValType) -> Val {
    if v.val_type() == t {
        return v;
    }
    let f = match v {
        Val::I32(x) => f64::from(x),
        Val::I64(x) => x as f64,
        Val::F32(x) => f64::from(x),
        Val::F64(x) => x,
        _ => return Val::default_of(t),
    };
    match t {
        ValType::I32 => Val::I32(match v {
            Val::I64(x) => x as i32,
            _ => f as i32,
        }),
        ValType::I64 => Val::I64(match v {
            Val::I32(x) => i64::from(x),
            _ => f as i64,
        }),
        ValType::F32 => Val::F32(f as f32),
        ValType::F64 => Val::F64(f),
        _ => Val::default_of(t),
    }
}

/// Coerces call arguments to the callee's parameter types (lenient numeric
/// conversion, matching the façade's historical behavior).
fn coerce_args(store: &Store<&Module>, addr: u32, args: &[Val]) -> Vec<Val> {
    match store.func_type(addr) {
        Some(ty) if ty.params.len() == args.len() => args
            .iter()
            .zip(&ty.params)
            .map(|(a, t)| coerce(*a, *t))
            .collect(),
        _ => args.to_vec(),
    }
}
