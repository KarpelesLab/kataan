use super::*;
use crate::wasm_rt::{Extern, GlobalType, HostMemories, ImportDesc, Module, Store, Val, ValType};
use alloc::rc::Rc;

/// A live `WebAssembly.Instance`: its own store (holding the instance and the
/// entities it imported) plus where its linear memory lives.
///
/// When the instance's memory is visible to JS (exported, or imported from a
/// `WebAssembly.Memory`), the Memory's `ArrayBuffer` byte store is the owner of
/// the bytes while wasm is idle; for the duration of a call they are *swapped*
/// (zero-copy) into the store, and handed back to JS around every host import
/// call — so a typed array or `DataView` over `Memory.buffer` is a live view
/// whenever JS can run, including inside imports.
pub(crate) struct WasmInst {
    store: Store<Rc<Module>>,
    inst: u32,
    /// The store address of memory 0, if the instance has a memory.
    mem_addr: Option<u32>,
}

impl Interp {
    /// The byte store of a `WebAssembly.Memory`'s current `ArrayBuffer`.
    fn wasm_mem_store(&self, mem_obj: Handle) -> Option<Handle> {
        self.realm
            .get_property(mem_obj, WASM_MEM_BUFFER)
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw)
            .and_then(|ab| self.array_buffer_bytes(ab))
    }

    /// Lends a Memory's bytes to the wasm store: moves them out of the
    /// `ArrayBuffer` into `dst` (expected empty).
    fn wasm_mem_lend(&mut self, mem_obj: Handle, dst: &mut Vec<u8>) {
        if let Some(bh) = self.wasm_mem_store(mem_obj) {
            self.realm.swap_owned_bytes(bh, dst);
        }
    }

    /// Hands the store's bytes in `src` back to the Memory. If wasm grew the
    /// memory meanwhile, the old `ArrayBuffer` is detached and a fresh one over
    /// the grown bytes becomes `Memory.buffer` (the JS API's "refresh").
    fn wasm_mem_return(&mut self, mem_obj: Handle, src: &mut Vec<u8>) {
        let pages = self
            .realm
            .get_property(mem_obj, WASM_MEM_PAGES)
            .and_then(|v| v.as_number())
            .unwrap_or(0.0) as usize;
        if src.len() == pages * WASM_PAGE {
            if let Some(bh) = self.wasm_mem_store(mem_obj) {
                self.realm.swap_owned_bytes(bh, src);
            }
        } else {
            let bytes = core::mem::take(src);
            self.wasm_mem_replace_buffer(mem_obj, bytes);
        }
    }

    /// Detaches `Memory.buffer` and installs a new `ArrayBuffer` owning `bytes`.
    pub(crate) fn wasm_mem_replace_buffer(&mut self, mem_obj: Handle, mut bytes: Vec<u8>) {
        if let Some(old) = self
            .realm
            .get_property(mem_obj, WASM_MEM_BUFFER)
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw)
        {
            self.detach_array_buffer(old);
        }
        let pages = bytes.len() / WASM_PAGE;
        let buf = self.array_buffer_from_bytes(&[]);
        if let Some(bh) = self.array_buffer_bytes(buf) {
            self.realm.swap_owned_bytes(bh, &mut bytes);
        }
        self.realm
            .set_hidden_property(mem_obj, WASM_MEM_BUFFER, NanBox::handle(buf.to_raw()));
        self.realm
            .set_hidden_property(mem_obj, WASM_MEM_PAGES, NanBox::number(pages as f64));
    }

    /// An `ArrayBuffer` that takes ownership of `bytes` (no copy).
    fn wasm_array_buffer_owning(&mut self, mut bytes: Vec<u8>) -> Handle {
        let buf = self.array_buffer_from_bytes(&[]);
        if let Some(bh) = self.array_buffer_bytes(buf) {
            self.realm.swap_owned_bytes(bh, &mut bytes);
        }
        buf
    }

    /// `importObject[module][field]`, or `undefined`.
    fn wasm_import_value(&self, imports_obj: NanBox, m: &str, f: &str) -> NanBox {
        imports_obj
            .as_handle()
            .map(Handle::from_raw)
            .and_then(|h| self.realm.get_property(h, m))
            .and_then(|ns| ns.as_handle())
            .map(Handle::from_raw)
            .and_then(|h| self.realm.get_property(h, f))
            .unwrap_or(NanBox::undefined())
    }

    fn wasm_link_error(&mut self, msg: &str) -> ExecError {
        let m = self.new_str(msg);
        ExecError::Throw(self.make_error(N_WASM_LINK_ERROR, Some(m)))
    }

    /// The JS functions bound to a module's function imports, in import order
    /// (a missing or non-callable one is a `LinkError`).
    fn wasm_import_fns(
        &mut self,
        module: &Module,
        imports_obj: NanBox,
    ) -> Result<Vec<NanBox>, ExecError> {
        let names: Vec<(String, String)> = module
            .import_names()
            .iter()
            .map(|(m, f)| ((*m).into(), (*f).into()))
            .collect();
        let mut fns = Vec::with_capacity(names.len());
        for (m, f) in &names {
            let func = self.wasm_import_value(imports_obj, m, f);
            if !func
                .as_handle()
                .is_some_and(|raw| self.is_callable(Handle::from_raw(raw)))
            {
                return Err(
                    self.wasm_link_error(&alloc::format!("import {m}.{f} is not a function"))
                );
            }
            fns.push(func);
        }
        Ok(fns)
    }

    /// Marshals a wasm value to JS (an `i64` becomes a `BigInt`).
    fn wasm_to_js(&mut self, v: Val) -> NanBox {
        match v {
            Val::I64(n) => {
                let big = crate::bignum::BigInt::from_i128(i128::from(n));
                NanBox::handle(self.realm.new_bigint(big).to_raw())
            }
            v => v.to_nanbox(),
        }
    }

    /// Marshals a JS value to a wasm value of type `t` (an `i64` takes a
    /// `BigInt`), or `None` if it cannot be converted.
    fn js_to_wasm(&mut self, v: NanBox, t: ValType) -> Option<Val> {
        if t == ValType::I64 {
            return v
                .as_handle()
                .map(Handle::from_raw)
                .and_then(|h| self.realm.bigint_at(h))
                .and_then(|b| b.to_i128())
                .map(|n| Val::I64(n as i64));
        }
        if !t.is_ref() {
            let n = self.realm.to_number(v);
            return Val::from_nanbox(NanBox::number(n), t);
        }
        Val::from_nanbox(v, t)
    }

    /// Invokes a WASM export wrapper: `data` carries the export name, the
    /// import object and the instance id keying the live [`WasmInst`].
    pub(crate) fn call_wasm_export(
        &mut self,
        data: crate::heap::Handle,
        args: &[NanBox],
    ) -> Result<NanBox, ExecError> {
        let name = self
            .realm
            .get_property(data, WASM_EXPORT)
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw)
            .and_then(|h| self.realm.string_value(h))
            .ok_or_else(|| self.wasm_compile_error("missing export name"))?;
        let imports_obj = self
            .realm
            .get_property(data, WASM_IMPORTS)
            .unwrap_or(NanBox::undefined());
        let inst_id = self
            .realm
            .get_property(data, WASM_INSTANCE_ID)
            .and_then(|v| v.as_number())
            .map(|n| n as u32)
            .ok_or_else(|| self.wasm_compile_error("missing instance"))?;
        // The instance is checked out for the duration of the call (the import
        // dispatcher borrows the engine mutably). A call back into the *same*
        // instance from one of its own imports finds it checked out.
        let Some(mut wi) = self.wasm_insts.remove(&inst_id) else {
            return Err(self.wasm_runtime_error(
                "re-entrant call into a WebAssembly instance from its own import",
            ));
        };
        let result = self.call_wasm_inst(&mut wi, inst_id, &name, imports_obj, args);
        self.wasm_insts.insert(inst_id, wi);
        result
    }

    fn call_wasm_inst(
        &mut self,
        wi: &mut WasmInst,
        inst_id: u32,
        name: &str,
        imports_obj: NanBox,
        args: &[NanBox],
    ) -> Result<NanBox, ExecError> {
        let Some(Extern::Func(addr)) = wi.store.export(wi.inst, name) else {
            return Err(self.wasm_compile_error("no such export"));
        };
        let ty = wi
            .store
            .func_type(addr)
            .cloned()
            .ok_or_else(|| self.wasm_compile_error("no such export"))?;
        let module = wi
            .store
            .instance_module(wi.inst)
            .ok_or_else(|| self.wasm_compile_error("missing module"))?
            .clone();
        let import_fns = self.wasm_import_fns(&module, imports_obj)?;
        // Missing arguments are `undefined` (ToNumber → NaN), extra ones ignored.
        let mut val_args = Vec::with_capacity(ty.params.len());
        for (i, t) in ty.params.iter().enumerate() {
            let v = args.get(i).copied().unwrap_or(NanBox::undefined());
            let val = self
                .js_to_wasm(v, *t)
                .ok_or_else(|| self.wasm_type_error("argument not coercible to wasm value"))?;
            val_args.push(val);
        }
        let results = self.wasm_run(wi, inst_id, &module, &import_fns, |store, host| {
            store.invoke_with_memories(addr, &val_args, host)
        })?;
        let results = results.map_err(|e| self.wasm_runtime_error(e.0))?;
        Ok(match results.len() {
            0 => NanBox::undefined(),
            1 => self.wasm_to_js(results[0]),
            _ => {
                let vals: Vec<NanBox> = results.iter().map(|v| self.wasm_to_js(*v)).collect();
                NanBox::handle(self.realm.new_array(vals).to_raw())
            }
        })
    }

    /// Runs `f` over the instance's store with the JS import dispatcher,
    /// lending the JS-visible memory (if any) to the store for the duration
    /// and handing it back to JS around each import call. Returns the wasm
    /// result, or the JS exception an import threw.
    fn wasm_run<T>(
        &mut self,
        wi: &mut WasmInst,
        inst_id: u32,
        module: &Module,
        import_fns: &[NanBox],
        f: impl FnOnce(
            &mut Store<Rc<Module>>,
            crate::wasm_rt::MemHost,
        ) -> Result<T, crate::wasm_rt::WasmRtError>,
    ) -> Result<Result<T, crate::wasm_rt::WasmRtError>, ExecError> {
        let import_types: Vec<crate::wasm_rt::FuncType> = (0..import_fns.len())
            .map(|i| module.func_type(i as u32).cloned().unwrap_or_default())
            .collect();
        let mem_obj = self.wasm_mem_objs.get(&inst_id).copied();
        let mem_addr = wi.mem_addr;
        if let (Some(mo), Some(a)) = (mem_obj, mem_addr)
            && let Some(m) = wi.store.memory_mut(a)
        {
            self.wasm_mem_lend(mo, m);
        }
        let mut thrown: Option<ExecError> = None;
        let result = {
            let me: &mut Self = self;
            let mut host = |i: usize, wargs: &[Val], mems: &mut HostMemories| {
                // JS may observe (or grow) the memory while the import runs.
                if let (Some(mo), Some(a)) = (mem_obj, mem_addr)
                    && let Some(m) = mems.memory_mut(a)
                {
                    me.wasm_mem_return(mo, m);
                }
                let nbargs: Vec<NanBox> = wargs.iter().map(|v| me.wasm_to_js(*v)).collect();
                let r = me.call(import_fns[i], &nbargs);
                if let (Some(mo), Some(a)) = (mem_obj, mem_addr)
                    && let Some(m) = mems.memory_mut(a)
                {
                    me.wasm_mem_lend(mo, m);
                }
                match r {
                    Ok(r) => {
                        let results = &import_types[i].results;
                        let parts: Vec<NanBox> = if results.len() > 1 {
                            let h = r.as_handle().map(Handle::from_raw);
                            (0..results.len())
                                .map(|k| {
                                    h.map_or(NanBox::undefined(), |h| me.realm.get_element(h, k))
                                })
                                .collect()
                        } else {
                            alloc::vec![r]
                        };
                        results
                            .iter()
                            .zip(parts)
                            .map(|(t, v)| {
                                me.js_to_wasm(v, *t).ok_or(crate::wasm_rt::WasmRtError(
                                    "import result not coercible",
                                ))
                            })
                            .collect()
                    }
                    Err(e) => {
                        thrown = Some(e);
                        Err(crate::wasm_rt::WasmRtError("host import threw"))
                    }
                }
            };
            f(&mut wi.store, &mut host)
        };
        // Always hand the memory back, even after a trap or a JS exception.
        if let (Some(mo), Some(a)) = (mem_obj, mem_addr)
            && let Some(m) = wi.store.memory_mut(a)
        {
            self.wasm_mem_return(mo, m);
        }
        if let Some(e) = thrown {
            return Err(e);
        }
        Ok(result)
    }

    /// A thrown `WebAssembly`-style `TypeError` for compile/instantiate failures.
    pub(crate) fn wasm_compile_error(&mut self, msg: &str) -> ExecError {
        let m = self.new_str(msg);
        ExecError::Throw(self.make_error(N_WASM_COMPILE_ERROR, Some(m)))
    }

    /// A thrown `WebAssembly.RuntimeError` for a trap raised while executing a module.
    pub(crate) fn wasm_runtime_error(&mut self, msg: &str) -> ExecError {
        let m = self.new_str(msg);
        ExecError::Throw(self.make_error(N_WASM_RUNTIME_ERROR, Some(m)))
    }

    pub(crate) fn wasm_type_error(&mut self, msg: &str) -> ExecError {
        let m = self.new_str(msg);
        ExecError::Throw(self.make_error(N_TYPE_ERROR, Some(m)))
    }

    /// Builds a `WebAssembly.Memory` object over `buf` (an ArrayBuffer): a `.buffer`
    /// accessor + `.grow`, with the page count and (optional) maximum recorded.
    pub(crate) fn make_wasm_memory_object(
        &mut self,
        buf: Handle,
        pages: usize,
        maximum: Option<usize>,
    ) -> Handle {
        let mem = self.realm.new_object();
        self.realm
            .set_hidden_property(mem, WASM_MEM_BUFFER, NanBox::handle(buf.to_raw()));
        self.realm
            .set_hidden_property(mem, WASM_MEM_PAGES, NanBox::number(pages as f64));
        self.realm.set_hidden_property(
            mem,
            WASM_MEM_MAX,
            maximum.map_or(NanBox::undefined(), |m| NanBox::number(m as f64)),
        );
        let getter = self.realm.new_bound_native(N_WASM_MEM_BUFFER_GET, mem);
        self.realm.define_accessor(
            mem,
            "buffer",
            NanBox::handle(getter.to_raw()),
            NanBox::undefined(),
        );
        let grow = self.realm.new_bound_native(N_WASM_MEM_GROW, mem);
        self.realm
            .set_property(mem, "grow", NanBox::handle(grow.to_raw()));
        mem
    }

    /// Builds a `WebAssembly.Table` object over an existing element array
    /// (`elems`), exposing `.length` + `get`/`set`/`grow` and recording an
    /// optional maximum. Shared by `new WebAssembly.Table` and exported tables.
    pub(crate) fn make_wasm_table_object(
        &mut self,
        elems: Handle,
        maximum: Option<usize>,
    ) -> Handle {
        let table = self.realm.new_object();
        self.realm
            .set_hidden_property(table, WASM_TABLE_ELEMS, NanBox::handle(elems.to_raw()));
        self.realm.set_hidden_property(
            table,
            WASM_TABLE_MAX,
            maximum.map_or(NanBox::undefined(), |m| NanBox::number(m as f64)),
        );
        let len_get = self.realm.new_bound_native(N_WASM_TABLE_LEN, table);
        self.realm.define_accessor(
            table,
            "length",
            NanBox::handle(len_get.to_raw()),
            NanBox::undefined(),
        );
        for (name, nid) in [
            ("get", N_WASM_TABLE_GET),
            ("set", N_WASM_TABLE_SET),
            ("grow", N_WASM_TABLE_GROW),
        ] {
            let f = self.realm.new_bound_native(nid, table);
            self.realm
                .set_property(table, name, NanBox::handle(f.to_raw()));
        }
        table
    }

    /// Builds a `WebAssembly.Global` object wrapping the already-coerced `value`
    /// of type `ty`, with a `.value` accessor (settable only when `mutable`).
    pub(crate) fn make_wasm_global(&mut self, value: NanBox, ty: &str, mutable: bool) -> NanBox {
        let g = self.realm.new_object();
        self.realm.set_hidden_property(g, WASM_GLOBAL_VALUE, value);
        let ty_v = self.new_str(ty);
        self.realm.set_hidden_property(g, WASM_GLOBAL_TYPE, ty_v);
        self.realm
            .set_hidden_property(g, WASM_GLOBAL_MUTABLE, NanBox::boolean(mutable));
        let getter = self.realm.new_bound_native(N_WASM_GLOBAL_GET, g);
        let setter = self.realm.new_bound_native(N_WASM_GLOBAL_SET, g);
        self.realm.define_accessor(
            g,
            "value",
            NanBox::handle(getter.to_raw()),
            NanBox::handle(setter.to_raw()),
        );
        self.realm.mark_hidden(g, "value"); // a prototype accessor in spec: non-enumerable
        // `valueOf()` returns the value (so a Global coerces numerically), reusing
        // the same getter native; it is non-enumerable.
        let value_of = self.realm.new_bound_native(N_WASM_GLOBAL_GET, g);
        self.realm
            .set_property(g, "valueOf", NanBox::handle(value_of.to_raw()));
        self.realm.mark_hidden(g, "valueOf");
        NanBox::handle(g.to_raw())
    }

    /// Coerces a JS value to a WASM `Global`'s value type: `i32` via ToInt32,
    /// `f32`/`f64` via ToNumber, `i64` to a `BigInt`.
    pub(crate) fn wasm_coerce_global(&mut self, ty: &str, v: NanBox) -> NanBox {
        match ty {
            "i32" => {
                // ToInt32 (modular: `1e100` wraps to 0, it does not saturate).
                let i = self.realm.to_int32(v);
                NanBox::number(f64::from(i))
            }
            "i64" => {
                if let Some(h) = v.as_handle().map(Handle::from_raw)
                    && self.realm.is_bigint(h)
                {
                    v
                } else {
                    let n = crate::bignum::BigInt::from_i128(self.realm.to_number(v) as i128);
                    NanBox::handle(self.realm.new_bigint(n).to_raw())
                }
            }
            // f32 (and f64) keep the JS number; f32 precision is not narrowed here.
            _ => NanBox::number(self.realm.to_number(v)),
        }
    }

    /// Decodes/validates `bytes_arr` and builds a `WebAssembly.Module` object that
    /// retains the source bytes (for later instantiation), or throws a `TypeError`.
    pub(crate) fn make_wasm_module(&mut self, bytes_arr: NanBox) -> Result<NanBox, ExecError> {
        let bytes = self
            .wasm_bytes(bytes_arr)
            .ok_or_else(|| self.wasm_compile_error("invalid module source"))?;
        crate::wasm_rt::Module::decode_with_limits(&bytes, &self.realm.limits.wasm)
            .map_err(|_| self.wasm_compile_error("invalid module"))?;
        let module = self.realm.new_object();
        self.realm.set_property(module, WASM_BYTES, bytes_arr);
        self.realm.mark_hidden(module, WASM_BYTES);
        self.realm
            .set_hidden_property(module, WASM_IS_MODULE, NanBox::boolean(true));
        Ok(NanBox::handle(module.to_raw()))
    }

    /// Builds an instance object (`{ exports: {…} }`) from module `bytes_arr`
    /// and an optional import object: resolves every import (functions,
    /// globals, `WebAssembly.Memory` objects; tables get a fresh table),
    /// instantiates the module once into its own store (applying segments and
    /// running the start function), and wraps its exports. Shared by
    /// `WebAssembly.instantiate` and `new WebAssembly.Instance`.
    #[allow(clippy::too_many_lines)]
    pub(crate) fn build_wasm_instance(
        &mut self,
        bytes_arr: NanBox,
        imports_obj: NanBox,
    ) -> Result<NanBox, ExecError> {
        let bytes = self
            .wasm_bytes(bytes_arr)
            .ok_or_else(|| self.wasm_compile_error("invalid module source"))?;
        let module = Module::decode_with_limits(&bytes, &self.realm.limits.wasm)
            .map_err(|_| self.wasm_compile_error("invalid module"))?;
        let module = Rc::new(module);
        let import_fns = self.wasm_import_fns(&module, imports_obj)?;

        let inst_id = self.wasm_next_id;
        self.wasm_next_id = self.wasm_next_id.wrapping_add(1);

        // Resolve the imports into store entities.
        let mut store: Store<Rc<Module>> = Store::new(*module.limits());
        let mut externs = Vec::with_capacity(module.imports().len());
        let mut func_i = 0u32;
        let mut imported_mem: Option<Handle> = None;
        let imports: Vec<crate::wasm_rt::Import> = module.imports().to_vec();
        for imp in &imports {
            let ext = match &imp.desc {
                ImportDesc::Func(t) => {
                    let ty = module.types().get(*t as usize).cloned().unwrap_or_default();
                    let a = store.alloc_host_func(ty, func_i);
                    func_i += 1;
                    Extern::Func(a)
                }
                ImportDesc::Global(gt) => {
                    let entry = self.wasm_import_value(imports_obj, &imp.module, &imp.name);
                    // A `WebAssembly.Global` carries its value in a hidden slot;
                    // otherwise the entry is itself the value.
                    let raw = entry
                        .as_handle()
                        .map(Handle::from_raw)
                        .and_then(|h| self.realm.get_property(h, WASM_GLOBAL_VALUE))
                        .unwrap_or(entry);
                    let v = self.js_to_wasm(raw, gt.ty).ok_or_else(|| {
                        self.wasm_link_error(&alloc::format!(
                            "imported global {}.{} not coercible",
                            imp.module,
                            imp.name
                        ))
                    })?;
                    let g = GlobalType {
                        ty: gt.ty,
                        mutable: gt.mutable,
                    };
                    Extern::Global(
                        store
                            .alloc_global(g, v)
                            .map_err(|e| self.wasm_link_error(e.0))?,
                    )
                }
                ImportDesc::Memory(mt) => {
                    let entry = self.wasm_import_value(imports_obj, &imp.module, &imp.name);
                    let mo = entry
                        .as_handle()
                        .map(Handle::from_raw)
                        .filter(|h| self.realm.get_property(*h, WASM_MEM_BUFFER).is_some())
                        .ok_or_else(|| {
                            self.wasm_link_error(&alloc::format!(
                                "import {}.{} is not a WebAssembly.Memory",
                                imp.module,
                                imp.name
                            ))
                        })?;
                    let max = self
                        .realm
                        .get_property(mo, WASM_MEM_MAX)
                        .and_then(|v| v.as_number())
                        .map(|m| m as u32);
                    let _ = mt;
                    imported_mem = Some(mo);
                    Extern::Memory(store.alloc_memory_from(Vec::new(), max))
                }
                ImportDesc::Table(tt) => Extern::Table(
                    store
                        .alloc_table(tt, Val::default_of(tt.elem))
                        .map_err(|e| self.wasm_link_error(e.0))?,
                ),
            };
            externs.push(ext);
        }
        let mem_import_addr = externs.iter().find_map(|e| match e {
            Extern::Memory(a) => Some(*a),
            _ => None,
        });
        // An imported memory is the JS-visible one: `wasm_run` lends its bytes
        // to the store, so the import limits check, the data segments and the
        // start function all see (and write) the real memory.
        if let Some(mo) = imported_mem {
            self.wasm_mem_objs.insert(inst_id, mo);
        }
        let mut wi = WasmInst {
            store,
            inst: 0,
            mem_addr: mem_import_addr,
        };
        let r = self.wasm_run(&mut wi, inst_id, &module, &import_fns, |store, host| {
            store
                .instantiate_with_memories(module.clone(), &externs, host)
                .map_err(|e| e.error().clone())
        });
        let inst = match r {
            Ok(Ok(i)) => i,
            Ok(Err(e)) => {
                self.wasm_mem_objs.remove(&inst_id);
                return Err(if e.0.contains("import") {
                    self.wasm_link_error(e.0)
                } else {
                    self.wasm_runtime_error(e.0)
                });
            }
            Err(js) => {
                self.wasm_mem_objs.remove(&inst_id);
                return Err(js);
            }
        };
        wi.inst = inst;
        wi.mem_addr = wi.store.instance_memory(inst, 0);

        let exports = self.realm.new_object();
        let mut fn_wrappers: Vec<(u32, NanBox)> = Vec::new();
        let export_list: Vec<crate::wasm_rt::Export> = module.exports().to_vec();
        for ex in &export_list {
            let Some(ext) = wi.store.export(inst, &ex.name) else {
                continue;
            };
            let value = match ext {
                Extern::Func(addr) => {
                    let data = self.realm.new_object();
                    self.realm.set_property(data, WASM_BYTES, bytes_arr);
                    self.realm.set_property(data, WASM_IMPORTS, imports_obj);
                    let name_v = self.new_str(&ex.name);
                    self.realm.set_property(data, WASM_EXPORT, name_v);
                    self.realm.set_property(
                        data,
                        WASM_INSTANCE_ID,
                        NanBox::number(f64::from(inst_id)),
                    );
                    let f = self.realm.new_bound_native(N_WASM_CALL, data);
                    let w = NanBox::handle(f.to_raw());
                    fn_wrappers.push((addr, w));
                    w
                }
                Extern::Global(a) => {
                    let Some((gt, val)) = wi.store.global(a) else {
                        continue;
                    };
                    let (value, ty) = self.wasm_global_export_value(val);
                    self.make_wasm_global(value, ty, gt.mutable)
                }
                Extern::Memory(a) => {
                    // A re-exported imported memory is the same Memory object.
                    let mo = match self.wasm_mem_objs.get(&inst_id).copied() {
                        Some(mo) => mo,
                        None => {
                            let max = wi.store.memory_max(a).map(|m| m as usize);
                            let bytes = wi
                                .store
                                .memory_mut(a)
                                .map(core::mem::take)
                                .unwrap_or_default();
                            let pages = bytes.len() / WASM_PAGE;
                            let buf = self.wasm_array_buffer_owning(bytes);
                            let mo = self.make_wasm_memory_object(buf, pages, max);
                            self.realm.set_hidden_property(
                                mo,
                                WASM_INSTANCE_ID,
                                NanBox::number(f64::from(inst_id)),
                            );
                            self.wasm_mem_objs.insert(inst_id, mo);
                            mo
                        }
                    };
                    NanBox::handle(mo.to_raw())
                }
                Extern::Table(_) => continue, // filled below, once all wrappers exist
            };
            self.realm.set_property(exports, &ex.name, value);
        }
        // Exported tables: a snapshot `WebAssembly.Table` whose `funcref` slots
        // holding an exported function surface that export's wrapper (other
        // references surface as `null`).
        for ex in &export_list {
            let Some(Extern::Table(a)) = wi.store.export(inst, &ex.name) else {
                continue;
            };
            let Some((_, size, max)) = wi.store.table_info(a) else {
                continue;
            };
            let mut js_elems: Vec<NanBox> = Vec::with_capacity(size as usize);
            for i in 0..size {
                let v = match wi.store.table_get(a, i) {
                    Some(Val::FuncRef(Some(f))) => fn_wrappers
                        .iter()
                        .find(|(addr, _)| *addr == f)
                        .map_or(NanBox::null(), |(_, w)| *w),
                    _ => NanBox::null(),
                };
                js_elems.push(v);
            }
            let arr = self.realm.new_array(js_elems);
            let table = self.make_wasm_table_object(arr, max.map(|m| m as usize));
            self.realm
                .set_property(exports, &ex.name, NanBox::handle(table.to_raw()));
        }
        self.wasm_insts.insert(inst_id, wi);

        let instance = self.realm.new_object();
        self.realm
            .set_property(instance, "exports", NanBox::handle(exports.to_raw()));
        // A (non-enumerable) marker so `instance instanceof WebAssembly.Instance`
        // matches, like the other `WebAssembly.*` boundary objects.
        self.realm.set_hidden_property(
            instance,
            WASM_INSTANCE_ID,
            NanBox::number(f64::from(inst_id)),
        );
        Ok(NanBox::handle(instance.to_raw()))
    }

    /// Converts a WASM global's `Val` to a `(JS value, type string)` pair for
    /// building a `WebAssembly.Global` (an `i64` becomes a `BigInt`).
    pub(crate) fn wasm_global_export_value(
        &mut self,
        val: crate::wasm_rt::Val,
    ) -> (NanBox, &'static str) {
        match val {
            crate::wasm_rt::Val::I32(_) => (val.to_nanbox(), "i32"),
            crate::wasm_rt::Val::F32(_) => (val.to_nanbox(), "f32"),
            crate::wasm_rt::Val::F64(_) => (val.to_nanbox(), "f64"),
            crate::wasm_rt::Val::I64(n) => {
                let big = crate::bignum::BigInt::from_i128(i128::from(n));
                (NanBox::handle(self.realm.new_bigint(big).to_raw()), "i64")
            }
            // Reference-typed globals surface as `null` on the JS side (the
            // engine does not yet map a non-null funcref/externref to a JS value).
            crate::wasm_rt::Val::FuncRef(_) => (NanBox::null(), "funcref"),
            crate::wasm_rt::Val::ExternRef(_) => (NanBox::null(), "externref"),
        }
    }

    /// Extracts a byte vector from a JS `BufferSource`-ish value for the WASM
    /// builtins, in priority order:
    /// (a) an `ArrayBuffer` object → the bytes of its `Cell::Bytes` store;
    /// (b) a typed-array view → the underlying buffer's bytes over the view's span
    ///     `[byte_offset .. byte_offset + length * elem_size]` (module sources are a
    ///     `Uint8Array`, so this reproduces the bytes exactly);
    /// (c) a raw `Cell::Bytes` store directly;
    /// (d) a plain JS array of byte numbers.
    /// Returns `None` if `v` isn't byte-like.
    pub(crate) fn wasm_bytes(&self, v: NanBox) -> Option<Vec<u8>> {
        let h = Handle::from_raw(v.as_handle()?);
        // (a) An ArrayBuffer object → the bytes of its backing store.
        if let Some(bytes_h) = self.array_buffer_bytes(h)
            && let Some(bytes) = self.realm.bytes_at(bytes_h)
        {
            return Some(bytes.to_vec());
        }
        // (b) A typed-array view → the underlying buffer's bytes for the view's span.
        if let Some(kind) = self.realm.typed_kind(h) {
            let buffer = self.realm.typed_buffer(h)?;
            let off = self.realm.typed_byte_offset(h).unwrap_or(0);
            let len = self.realm.typed_len(h).unwrap_or(0);
            let span = len * crate::realm::typed_elem_size(kind);
            let bytes = self.realm.bytes_at(buffer)?;
            return Some(bytes.get(off..off + span).unwrap_or(&[]).to_vec());
        }
        // (c) A raw byte store directly.
        if let Some(bytes) = self.realm.bytes_at(h) {
            return Some(bytes.to_vec());
        }
        // (d) A plain JS array of byte numbers.
        let elems = self.realm.array_elements(h)?;
        Some(
            elems
                .iter()
                .map(|e| e.as_number().unwrap_or(0.0) as u8)
                .collect(),
        )
    }
}
