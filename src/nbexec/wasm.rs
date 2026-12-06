//! The `WebAssembly` JS API over the engine's single shared store.
//!
//! Every module instance the program creates lives in one
//! [`Store`](crate::wasm_rt::Store) owned by the interpreter, exactly like the
//! spec's store: an exported function, table, global or memory is a store
//! address, so passing it to another instance's imports links the two
//! directly, and the JS objects wrapping it (`WebAssembly.Table`,
//! `WebAssembly.Global`, `WebAssembly.Memory`, Exported Functions) are *live*
//! views of that address, one object per address.
//!
//! **Re-entrancy.** While wasm runs, the store is moved out of the interpreter
//! into the call; a host import puts it back for the duration of the JS call
//! (the suspended wasm activation keeps only indices — see
//! [`StoreHost`](crate::wasm_rt::StoreHost)), so JS may call any export again,
//! including one of the calling instance, instantiate modules, or touch
//! tables/globals, and wasm resumes over the updated store.
//!
//! **Memories.** A memory visible to JS keeps its bytes in its `ArrayBuffer`
//! whenever JS can run, and is marked *external* in the store. Code of an
//! instance using it faults it in (`HOST_MEMORY_FAULT`): the bytes are swapped
//! (zero-copy) into the store for the rest of the wasm call, and back before
//! every host import call and at the end. A call costs only the memories it
//! touches, however many others JS keeps alive.
//!
//! **Lifetime.** Store entities are collected with their JS wrappers
//! ([`WasmGc`]): a live wrapper keeps its entity alive, a live entity keeps
//! everything it reaches in the store (an instance its functions, tables,
//! memories, globals and segments; a function its instance; a `funcref` its
//! function) and, on the JS side, its own wrapper, the JS function behind a
//! host function and the values of its `externref`s. What no live wrapper
//! reaches is freed when the collector runs, and its slot reused.
//!
//! **`externref`.** A JS value crossing into wasm as an `externref` becomes a
//! token: an index into [`WasmState::externs`], a table the garbage collector
//! traces as a root. Tokens the store no longer holds (in any table, global or
//! element segment) are reclaimed while wasm is idle, so the JS value stays
//! alive exactly as long as wasm can still hand it back — identity included.

use super::*;
use crate::wasm_rt::{
    Extern, FuncType, GlobalType, ImportDesc, InstantiateError, Module, Store, TableType, Val,
    ValType, WasmRtError,
};
use alloc::collections::BTreeMap;
use alloc::rc::Rc;

/// Hidden slot on an Exported Function's data object: its store address.
const WASM_FUNC_ADDR: &str = "\u{0}wfunc";
/// Hidden slot on a `WebAssembly.Global`: its store address.
pub(super) const WASM_GLOBAL_ADDR: &str = "\u{0}gaddr";
/// Hidden slot on a `WebAssembly.Table`: its store address.
pub(super) const WASM_TABLE_ADDR: &str = "\u{0}taddr";
/// Hidden slot on a `WebAssembly.Memory`: its store address.
const WASM_MEM_ADDR: &str = "\u{0}maddr";
/// Hidden slots on a streaming reaction's data: instantiate (vs compile), and
/// the import object.
const WASM_STREAM_MODE: &str = "\u{0}wsmode";
const WASM_STREAM_IMPORTS: &str = "\u{0}wsimports";

/// The JS API's refusal to marshal a `v128`.
const V128_JS: &str = "a v128 value cannot be passed between JavaScript and WebAssembly";

/// Whether a function type mentions `v128` (such a function is not callable
/// across the JS boundary).
fn has_v128(ty: &FuncType) -> bool {
    ty.params
        .iter()
        .chain(&ty.results)
        .any(|t| *t == ValType::V128)
}

/// The interpreter's WebAssembly world.
pub(crate) struct WasmState {
    /// The one store every instance lives in. Moved out for the duration of a
    /// wasm call and put back around each host import call, so it is here
    /// whenever JS runs.
    store: Store<Rc<Module>>,
    /// The `WebAssembly.Memory` object of each JS-visible memory, by address.
    mem_objs: BTreeMap<u32, Handle>,
    /// The `WebAssembly.Table` object of each JS-visible table, by address.
    table_objs: BTreeMap<u32, Handle>,
    /// The `WebAssembly.Global` object of each JS-visible global, by address.
    global_objs: BTreeMap<u32, Handle>,
    /// The Exported Function of each JS-visible function, by address.
    func_objs: BTreeMap<u32, Handle>,
    /// The JS callable (and wasm type) behind each host function, by host id
    /// (`undefined` when the id is free).
    host_fns: Vec<(NanBox, FuncType)>,
    /// Free host ids (their store functions were collected).
    host_free: Vec<u32>,
    /// The JS value behind each `externref` token (`undefined` when free).
    externs: Vec<NanBox>,
    /// Free `externref` tokens.
    extern_free: Vec<u32>,
    /// Live-token count at which the next idle-time sweep runs.
    extern_sweep_at: usize,
    /// JS-visible memories whose bytes are lent to the store for the wasm
    /// call in flight (each was faulted in by the interpreter; all go back to
    /// their `ArrayBuffer`s before JS runs again).
    lent: Vec<u32>,
    /// Nesting depth of wasm calls in flight (0 = wasm idle).
    depth: u32,
    /// Nesting depth of JS API operations that may hold freshly made
    /// `externref` tokens not yet stored (no sweep may run meanwhile).
    marshaling: u32,
}

impl WasmState {
    pub(crate) fn new(limits: crate::limits::WasmLimits) -> Self {
        WasmState {
            store: Store::new(limits),
            mem_objs: BTreeMap::new(),
            table_objs: BTreeMap::new(),
            global_objs: BTreeMap::new(),
            func_objs: BTreeMap::new(),
            host_fns: Vec::new(),
            host_free: Vec::new(),
            externs: Vec::new(),
            extern_free: Vec::new(),
            extern_sweep_at: 1024,
            lent: Vec::new(),
            depth: 0,
            marshaling: 0,
        }
    }

    /// The heap objects the WebAssembly world keeps alive unconditionally
    /// (for the GC root set). While wasm is idle that is nothing: the store
    /// and the JS objects around it are traced together by [`WasmGc`] — a JS
    /// wrapper keeps its store entity alive, and a live entity its wrapper,
    /// the JS functions it calls and the values it holds as `externref`s.
    /// (No collection runs while wasm is busy; should one, everything is
    /// rooted.)
    pub(crate) fn gc_roots(&self, out: &mut Vec<Handle>) {
        if !self.busy() {
            return;
        }
        out.extend(self.mem_objs.values().copied());
        out.extend(self.table_objs.values().copied());
        out.extend(self.global_objs.values().copied());
        out.extend(self.func_objs.values().copied());
        for v in self
            .host_fns
            .iter()
            .map(|(f, _)| f)
            .chain(self.externs.iter())
        {
            if let Some(raw) = v.as_handle() {
                out.push(Handle::from_raw(raw));
            }
        }
    }

    /// Whether a wasm call is in flight (so the store is not idle).
    pub(crate) fn busy(&self) -> bool {
        self.depth != 0 || self.marshaling != 0
    }

    /// Live-entity counts of the shared store (tests and diagnostics).
    pub(crate) fn stats(&self) -> crate::wasm_rt::StoreStats {
        self.store.stats()
    }

    /// Reclaims every `externref` token the store no longer holds. Only while
    /// wasm is idle: a running activation may hold tokens on its stack.
    fn sweep_externs(&mut self) {
        if self.busy() || self.externs.is_empty() {
            return;
        }
        let mut live = alloc::vec![false; self.externs.len()];
        self.store.for_each_externref(&mut |t| {
            if let Some(l) = live.get_mut(t as usize) {
                *l = true;
            }
        });
        // Trailing free tokens are dropped outright; the rest are recycled.
        while live.last() == Some(&false) {
            live.pop();
        }
        self.externs.truncate(live.len());
        self.extern_free.clear();
        for (i, l) in live.iter().enumerate() {
            if !l {
                self.externs[i] = NanBox::undefined();
                self.extern_free.push(i as u32);
            }
        }
        let n_live = self.externs.len() - self.extern_free.len();
        self.extern_sweep_at = (n_live * 2).max(1024);
    }
}

/// One garbage collection's view of the WebAssembly world: the store is
/// marked from the JS wrappers the collector finds alive, and everything a
/// marked entity holds — its own wrapper (so identity survives), the JS
/// function behind a host function, the values of the `externref`s it holds
/// — goes back to the collector, to a fixpoint (the collector's ephemeron
/// loop). After marking, [`prune`](Self::prune) frees every store entity no
/// live wrapper reaches, drops the dead wrappers' entries and recycles host
/// ids and `externref` tokens.
pub(crate) struct WasmGc<'a> {
    w: &'a mut WasmState,
    reach: Option<crate::wasm_rt::Reach>,
}

impl<'a> WasmGc<'a> {
    pub(crate) fn new(w: &'a mut WasmState) -> Self {
        WasmGc { w, reach: None }
    }

    /// The ephemeron step: marks the store from every wrapper `live` holds
    /// that has not seeded the marking yet, pushing what the newly reached
    /// entities keep alive into `extra`.
    pub(crate) fn expand(&mut self, live: &dyn crate::gc::LiveSet, extra: &mut Vec<Handle>) {
        use crate::wasm_rt::Reached;
        let w = &*self.w;
        if w.busy() {
            return;
        }
        let reach = self.reach.get_or_insert_with(|| w.store.reach());
        let mut found = |r: Reached| {
            let v = match r {
                Reached::Entity(e) => {
                    let (map, a) = match e {
                        Extern::Func(a) => (&w.func_objs, a),
                        Extern::Table(a) => (&w.table_objs, a),
                        Extern::Memory(a) => (&w.mem_objs, a),
                        Extern::Global(a) => (&w.global_objs, a),
                    };
                    if let Some(h) = map.get(&a) {
                        extra.push(*h);
                    }
                    return;
                }
                Reached::HostFunc(id) => w.host_fns.get(id as usize).map(|f| f.0),
                Reached::ExternRef(t) => w.externs.get(t as usize).copied(),
            };
            if let Some(raw) = v.and_then(NanBox::as_handle) {
                extra.push(Handle::from_raw(raw));
            }
        };
        let maps = [
            (&w.func_objs, Extern::Func as fn(u32) -> Extern),
            (&w.table_objs, Extern::Table),
            (&w.mem_objs, Extern::Memory),
            (&w.global_objs, Extern::Global),
        ];
        for (map, kind) in maps {
            for (a, h) in map {
                let e = kind(*a);
                if live.contains(h) && !reach.contains(e) {
                    w.store.reach_from(reach, e, &mut found);
                }
            }
        }
    }

    /// After marking: frees the unreached store entities and forgets every
    /// JS value the sweep is about to free.
    pub(crate) fn prune(&mut self, live: &dyn crate::gc::LiveSet) {
        let w = &mut *self.w;
        let Some(reach) = self.reach.take() else {
            return;
        };
        let mut freed = Vec::new();
        w.store.sweep(&reach, &mut |id| freed.push(id));
        for id in freed {
            if let Some(slot) = w.host_fns.get_mut(id as usize) {
                *slot = (NanBox::undefined(), FuncType::default());
                w.host_free.push(id);
            }
        }
        // A live entity kept its wrapper alive, so a dead wrapper's entity
        // was just freed (a memory's bytes die with its `ArrayBuffer`).
        for map in [
            &mut w.func_objs,
            &mut w.table_objs,
            &mut w.mem_objs,
            &mut w.global_objs,
        ] {
            map.retain(|_, h| live.contains(h));
        }
        w.sweep_externs();
    }
}

/// Parses a JS API value-type string (`"anyfunc"` is the legacy `funcref`).
fn parse_val_type(s: &str) -> Option<ValType> {
    Some(match s {
        "i32" => ValType::I32,
        "i64" => ValType::I64,
        "f32" => ValType::F32,
        "f64" => ValType::F64,
        "externref" => ValType::ExternRef,
        "anyfunc" | "funcref" => ValType::FuncRef,
        _ => return None,
    })
}

impl Interp {
    // ----- errors -----------------------------------------------------------

    fn wasm_link_error(&mut self, msg: &str) -> ExecError {
        let m = self.new_str(msg);
        ExecError::Throw(self.make_error(N_WASM_LINK_ERROR, Some(m)))
    }

    /// A thrown `WebAssembly.CompileError`.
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

    fn wasm_range_error(&mut self, msg: &str) -> ExecError {
        let m = self.new_str(msg);
        ExecError::Throw(self.make_error(N_RANGE_ERROR, Some(m)))
    }

    /// Re-applies the realm's (embedder-tunable) wasm limits to the store.
    fn wasm_sync_limits(&mut self) {
        let l = self.realm.limits.wasm;
        self.wasm.store.set_limits(l);
    }

    // ----- externref tokens -------------------------------------------------

    /// The `externref` token for JS value `v` (a fresh one per crossing: wasm
    /// cannot compare `externref`s, and the token maps back to `v` itself, so
    /// identity round-trips).
    fn wasm_extern_token(&mut self, v: NanBox) -> u64 {
        let w = &mut *self.wasm;
        if let Some(i) = w.extern_free.pop() {
            w.externs[i as usize] = v;
            u64::from(i)
        } else {
            w.externs.push(v);
            (w.externs.len() - 1) as u64
        }
    }

    /// Reclaims every `externref` token the store no longer holds. Only while
    /// wasm is idle: a running activation may hold tokens on its stack.
    pub(crate) fn wasm_sweep_externs(&mut self) {
        self.wasm.sweep_externs();
    }

    /// Live-entity counts of the shared WebAssembly store: how many
    /// instances, functions, tables, memories and globals are alive, and the
    /// linear-memory bytes the store itself holds. Entities become
    /// collectable once neither JS nor a live instance can reach them; a
    /// garbage collection frees them.
    #[must_use]
    pub fn wasm_store_stats(&self) -> crate::wasm_rt::StoreStats {
        self.wasm.stats()
    }

    /// Sweeps the `externref` tokens when enough have accumulated since the
    /// last sweep (called at the outermost entry, before new tokens are made).
    fn wasm_maybe_sweep(&mut self) {
        let w = &*self.wasm;
        if w.depth == 0
            && w.marshaling == 0
            && w.externs.len() - w.extern_free.len() >= w.extern_sweep_at
        {
            self.wasm_sweep_externs();
        }
    }

    /// Runs a JS API operation that marshals values into the store: first an
    /// opportunistic `externref` sweep, then `f` with sweeps held off (the
    /// tokens it makes live only on the Rust stack until they are stored).
    fn wasm_marshal<T>(&mut self, f: impl FnOnce(&mut Self) -> T) -> T {
        self.wasm_maybe_sweep();
        self.wasm.marshaling += 1;
        let r = f(self);
        self.wasm.marshaling -= 1;
        r
    }

    // ----- value marshaling -------------------------------------------------

    /// The Exported Function for function address `addr` (one per address).
    fn wasm_func_object(&mut self, addr: u32) -> Handle {
        if let Some(f) = self.wasm.func_objs.get(&addr) {
            return *f;
        }
        let data = self.realm.new_object();
        self.realm
            .set_hidden_property(data, WASM_FUNC_ADDR, NanBox::number(f64::from(addr)));
        let f = self.realm.new_bound_native(N_WASM_CALL, data);
        self.wasm.func_objs.insert(addr, f);
        f
    }

    /// The function address behind `v` if it is an Exported Function.
    fn wasm_exported_func_addr(&self, v: NanBox) -> Option<u32> {
        let h = Handle::from_raw(v.as_handle()?);
        let (id, data) = self.realm.bound_native_at(h)?;
        if id != N_WASM_CALL {
            return None;
        }
        self.realm
            .get_property(data, WASM_FUNC_ADDR)
            .and_then(|v| v.as_number())
            .map(|n| n as u32)
    }

    /// `ToJSValue`: marshals a wasm value to JS (an `i64` becomes a `BigInt`,
    /// a `funcref` its Exported Function, an `externref` the JS value it
    /// carries).
    fn wasm_to_js(&mut self, v: Val) -> NanBox {
        match v {
            Val::I64(n) => {
                let big = crate::bignum::BigInt::from_i128(i128::from(n));
                NanBox::handle(self.realm.new_bigint(big).to_raw())
            }
            Val::FuncRef(Some(a)) => NanBox::handle(self.wasm_func_object(a).to_raw()),
            Val::ExternRef(Some(t)) => self
                .wasm
                .externs
                .get(t as usize)
                .copied()
                .unwrap_or(NanBox::undefined()),
            v => v.to_nanbox(),
        }
    }

    /// `ToWebAssemblyValue`: marshals JS value `v` to a wasm value of type
    /// `t`. Throws a `TypeError` where the JS API does (a non-`BigInt` for
    /// `i64`, a non-Exported-Function for `funcref`); runs user `valueOf` for
    /// the numeric types.
    fn js_to_wasm(&mut self, v: NanBox, t: ValType) -> Result<Val, ExecError> {
        Ok(match t {
            ValType::I32 => {
                let n = self.coerce_to_number(v)?;
                Val::I32(self.realm.to_int32(n))
            }
            ValType::F32 => {
                let n = self.coerce_to_number(v)?;
                Val::F32(self.realm.to_number(n) as f32)
            }
            ValType::F64 => {
                let n = self.coerce_to_number(v)?;
                Val::F64(self.realm.to_number(n))
            }
            ValType::I64 => Val::I64(self.wasm_to_bigint64(v)?),
            ValType::V128 => return Err(self.wasm_type_error(V128_JS)),
            ValType::ExternRef => {
                if v.is_null() {
                    Val::ExternRef(None)
                } else {
                    Val::ExternRef(Some(self.wasm_extern_token(v)))
                }
            }
            ValType::FuncRef => {
                if v.is_null() {
                    Val::FuncRef(None)
                } else {
                    let a = self.wasm_exported_func_addr(v).ok_or_else(|| {
                        self.wasm_type_error("funcref value must be null or an exported function")
                    })?;
                    Val::FuncRef(Some(a))
                }
            }
        })
    }

    /// `ToBigInt64`: a `BigInt` (or boolean / numeric string) wrapped to 64
    /// bits; a Number is a `TypeError`, as in `ToBigInt`.
    fn wasm_to_bigint64(&mut self, v: NanBox) -> Result<i64, ExecError> {
        if let Some(b) = v
            .as_handle()
            .map(Handle::from_raw)
            .and_then(|h| self.realm.bigint_at(h))
        {
            return Ok(b.to_u64_wrapping() as i64);
        }
        if let Some(b) = v.as_boolean() {
            return Ok(i64::from(b));
        }
        if let Some(h) = v.as_handle().map(Handle::from_raw)
            && let Some(s) = self.realm.string_value(h)
        {
            let t = s.trim();
            let t = if t.is_empty() { "0" } else { t };
            if let Some(b) = crate::bignum::BigInt::from_str_radix(t, 10) {
                return Ok(b.to_u64_wrapping() as i64);
            }
            let m = self.new_str("cannot convert string to a BigInt");
            return Err(ExecError::Throw(self.make_error(N_SYNTAX_ERROR, Some(m))));
        }
        Err(self.wasm_type_error("cannot convert value to a BigInt (i64)"))
    }

    /// `DefaultValue(t)`: zero, `ref.null func`, or — for `externref` — the
    /// JS `undefined` (the JS API's default for a missing argument).
    fn wasm_default_value(&mut self, t: ValType) -> Val {
        if t == ValType::ExternRef {
            Val::ExternRef(Some(self.wasm_extern_token(NanBox::undefined())))
        } else {
            Val::default_of(t)
        }
    }

    /// `args[i]` converted to `t`, or `DefaultValue(t)` when it is missing.
    fn wasm_arg_or_default(
        &mut self,
        args: &[NanBox],
        i: usize,
        t: ValType,
    ) -> Result<Val, ExecError> {
        match args.get(i) {
            Some(v) if !v.is_undefined() => self.js_to_wasm(*v, t),
            _ => Ok(self.wasm_default_value(t)),
        }
    }

    // ----- running wasm -----------------------------------------------------

    /// Runs `f` over the store with the JS import dispatcher. The store is
    /// moved out of the interpreter for the duration; each host call hands it
    /// (and the JS-visible memories) back while the JS function runs, so JS
    /// can re-enter. Returns the wasm result, or the JS exception an import
    /// threw.
    fn wasm_run<T>(
        &mut self,
        f: impl FnOnce(
            &mut Store<Rc<Module>>,
            crate::wasm_rt::StoreHost<Rc<Module>>,
        ) -> Result<T, WasmRtError>,
    ) -> Result<Result<T, WasmRtError>, ExecError> {
        let limits = self.realm.limits.wasm;
        let mut store = core::mem::replace(&mut self.wasm.store, Store::new(limits));
        store.set_limits(limits);
        self.wasm.depth += 1;
        let mut thrown: Option<ExecError> = None;
        let result = {
            let me: &mut Self = self;
            let mut host = |id: usize, wargs: &[Val], store: &mut Store<Rc<Module>>| {
                // Code about to run needs a JS-visible memory: lend it.
                if id == crate::wasm_rt::HOST_MEMORY_FAULT {
                    if let Some(Val::I32(a)) = wargs.first() {
                        me.wasm_mem_lend(store, *a as u32);
                    }
                    return Ok(Vec::new());
                }
                // Give JS the store and the memories while the import runs
                // (wasm faults them back in as it touches them).
                me.wasm_mem_return_all(store);
                core::mem::swap(store, &mut me.wasm.store);
                let r = me.wasm_call_import(id, wargs);
                core::mem::swap(store, &mut me.wasm.store);
                r.map_err(|e| {
                    thrown = Some(e);
                    WasmRtError("host import threw")
                })
            };
            f(&mut store, &mut host)
        };
        self.wasm.depth -= 1;
        self.wasm_mem_return_all(&mut store);
        self.wasm.store = store;
        if let Some(e) = thrown {
            return Err(e);
        }
        Ok(result)
    }

    /// Calls the JS function behind host function `id` with wasm arguments,
    /// converting its result(s) back (an array-like for multiple results).
    fn wasm_call_import(&mut self, id: usize, wargs: &[Val]) -> Result<Vec<Val>, ExecError> {
        let Some((func, ty)) = self.wasm.host_fns.get(id).cloned() else {
            return Err(self.wasm_runtime_error("missing host function for import"));
        };
        if has_v128(&ty) {
            return Err(self.wasm_type_error(V128_JS));
        }
        let nbargs: Vec<NanBox> = wargs.iter().map(|v| self.wasm_to_js(*v)).collect();
        let r = self.call(func, &nbargs)?;
        match ty.results.len() {
            0 => Ok(Vec::new()),
            1 => Ok(alloc::vec![self.js_to_wasm(r, ty.results[0])?]),
            n => {
                let h = r
                    .as_handle()
                    .map(Handle::from_raw)
                    .ok_or_else(|| self.wasm_type_error("import must return an iterable"))?;
                let len = self
                    .realm
                    .get_property(h, "length")
                    .map_or(0.0, |v| self.realm.to_number(v));
                if len as usize != n {
                    return Err(self.wasm_type_error("import returned the wrong number of results"));
                }
                let mut out = Vec::with_capacity(n);
                for (k, t) in ty.results.iter().enumerate() {
                    let v = self.realm.get_element(h, k);
                    out.push(self.js_to_wasm(v, *t)?);
                }
                Ok(out)
            }
        }
    }

    /// Invokes an Exported Function: `data` carries its store address.
    pub(crate) fn call_wasm_export(
        &mut self,
        data: Handle,
        args: &[NanBox],
    ) -> Result<NanBox, ExecError> {
        self.wasm_marshal(|me| me.call_wasm_export_inner(data, args))
    }

    fn call_wasm_export_inner(
        &mut self,
        data: Handle,
        args: &[NanBox],
    ) -> Result<NanBox, ExecError> {
        let addr = self
            .realm
            .get_property(data, WASM_FUNC_ADDR)
            .and_then(|v| v.as_number())
            .map(|n| n as u32)
            .ok_or_else(|| self.wasm_runtime_error("not an exported function"))?;
        let ty = self
            .wasm
            .store
            .func_type(addr)
            .cloned()
            .ok_or_else(|| self.wasm_runtime_error("no such function"))?;
        if has_v128(&ty) {
            return Err(self.wasm_type_error(V128_JS));
        }
        // Missing arguments are `undefined`, extra ones are ignored. All JS
        // coercion happens before wasm starts.
        let mut val_args = Vec::with_capacity(ty.params.len());
        for (i, t) in ty.params.iter().enumerate() {
            let v = args.get(i).copied().unwrap_or(NanBox::undefined());
            val_args.push(self.js_to_wasm(v, *t)?);
        }
        let results = self
            .wasm_run(|store, host| store.invoke_reentrant(addr, &val_args, host))?
            .map_err(|e| self.wasm_runtime_error(e.0))?;
        Ok(match results.len() {
            0 => NanBox::undefined(),
            1 => self.wasm_to_js(results[0]),
            _ => {
                let vals: Vec<NanBox> = results.iter().map(|v| self.wasm_to_js(*v)).collect();
                NanBox::handle(self.realm.new_array(vals).to_raw())
            }
        })
    }

    // ----- memories ---------------------------------------------------------

    /// The byte store of a `WebAssembly.Memory`'s current `ArrayBuffer`.
    fn wasm_mem_store(&self, mem_obj: Handle) -> Option<Handle> {
        self.realm
            .get_property(mem_obj, WASM_MEM_BUFFER)
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw)
            .and_then(|ab| self.array_buffer_bytes(ab))
    }

    /// Lends JS-visible memory `addr`'s bytes to `store` (the interpreter
    /// faulted on it); its `ArrayBuffer` is left empty until
    /// [`wasm_mem_return_all`](Self::wasm_mem_return_all).
    fn wasm_mem_lend(&mut self, store: &mut Store<Rc<Module>>, addr: u32) {
        if !store.memory_is_external(addr) {
            return;
        }
        let mo = self.wasm.mem_objs.get(&addr).copied();
        if let (Some(bh), Some(dst)) = (
            mo.and_then(|mo| self.wasm_mem_store(mo)),
            store.memory_mut(addr),
        ) {
            self.realm.swap_owned_bytes(bh, dst);
        }
        store.set_memory_external(addr, false);
        self.wasm.lent.push(addr);
    }

    /// Hands every lent memory's bytes back to its `ArrayBuffer` (so only
    /// the memories a call touched cost anything). A memory wasm grew
    /// meanwhile gets a fresh `ArrayBuffer` (the old one is detached — the
    /// JS API's "refresh the buffer").
    fn wasm_mem_return_all(&mut self, store: &mut Store<Rc<Module>>) {
        let lent = core::mem::take(&mut self.wasm.lent);
        for addr in lent {
            store.set_memory_external(addr, true);
            let Some(mo) = self.wasm.mem_objs.get(&addr).copied() else {
                continue;
            };
            let Some(src) = store.memory_mut(addr) else {
                continue;
            };
            let pages = self
                .realm
                .get_property(mo, WASM_MEM_PAGES)
                .and_then(|v| v.as_number())
                .unwrap_or(0.0) as usize;
            if src.len() == pages * WASM_PAGE {
                if let Some(bh) = self.wasm_mem_store(mo) {
                    self.realm.swap_owned_bytes(bh, src);
                }
            } else {
                let bytes = core::mem::take(src);
                self.wasm_mem_replace_buffer(mo, bytes);
            }
        }
    }

    /// Detaches `Memory.buffer` and installs a new `ArrayBuffer` owning `bytes`.
    pub(crate) fn wasm_mem_replace_buffer(&mut self, mem_obj: Handle, bytes: Vec<u8>) {
        if let Some(old) = self
            .realm
            .get_property(mem_obj, WASM_MEM_BUFFER)
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw)
        {
            self.detach_array_buffer(old);
        }
        let pages = bytes.len() / WASM_PAGE;
        let buf = self.wasm_array_buffer_owning(bytes);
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

    /// Builds a `WebAssembly.Memory` object over `buf` (an ArrayBuffer): a `.buffer`
    /// accessor + `.grow`, with the page count and (optional) maximum recorded.
    fn make_wasm_memory_object(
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

    /// `new WebAssembly.Memory(...)`'s object: a fresh store memory whose bytes
    /// `buf` (of `pages` pages) owns while wasm is idle.
    pub(crate) fn wasm_new_memory(
        &mut self,
        buf: Handle,
        pages: usize,
        maximum: Option<usize>,
    ) -> Handle {
        let mo = self.make_wasm_memory_object(buf, pages, maximum);
        let max = maximum.map(|m| m.min(u32::MAX as usize) as u32);
        let addr = self.wasm.store.alloc_memory_from(Vec::new(), max);
        self.wasm_register_memory(mo, addr);
        mo
    }

    fn wasm_register_memory(&mut self, mo: Handle, addr: u32) {
        self.realm
            .set_hidden_property(mo, WASM_MEM_ADDR, NanBox::number(f64::from(addr)));
        self.wasm.mem_objs.insert(addr, mo);
        // The bytes live in the `ArrayBuffer`; wasm faults them in.
        self.wasm.store.set_memory_external(addr, true);
    }

    /// The `WebAssembly.Memory` for memory `addr` (created on first export:
    /// the bytes move from the store into its `ArrayBuffer`).
    fn wasm_memory_object(&mut self, addr: u32) -> Handle {
        if let Some(mo) = self.wasm.mem_objs.get(&addr) {
            return *mo;
        }
        let max = self.wasm.store.memory_max(addr).map(|m| m as usize);
        let bytes = self
            .wasm
            .store
            .memory_mut(addr)
            .map(core::mem::take)
            .unwrap_or_default();
        let pages = bytes.len() / WASM_PAGE;
        let buf = self.wasm_array_buffer_owning(bytes);
        let mo = self.make_wasm_memory_object(buf, pages, max);
        self.wasm_register_memory(mo, addr);
        mo
    }

    // ----- globals ----------------------------------------------------------

    /// The `WebAssembly.Global` for global `addr` (one object per address; it
    /// reads and writes the store, so it is live in both directions).
    fn wasm_global_object(&mut self, addr: u32) -> Handle {
        if let Some(g) = self.wasm.global_objs.get(&addr) {
            return *g;
        }
        let g = self.realm.new_object();
        self.realm
            .set_hidden_property(g, WASM_GLOBAL_ADDR, NanBox::number(f64::from(addr)));
        let getter = self.realm.new_bound_native(N_WASM_GLOBAL_GET, g);
        let setter = self.realm.new_bound_native(N_WASM_GLOBAL_SET, g);
        self.realm.define_accessor(
            g,
            "value",
            NanBox::handle(getter.to_raw()),
            NanBox::handle(setter.to_raw()),
        );
        self.realm.mark_hidden(g, "value"); // a prototype accessor in spec: non-enumerable
        // `valueOf()` returns the value (so a Global coerces numerically).
        let value_of = self.realm.new_bound_native(N_WASM_GLOBAL_GET, g);
        self.realm
            .set_property(g, "valueOf", NanBox::handle(value_of.to_raw()));
        self.realm.mark_hidden(g, "valueOf");
        self.wasm.global_objs.insert(addr, g);
        g
    }

    fn wasm_obj_addr(&self, obj: Handle, slot: &str) -> Option<u32> {
        self.realm
            .get_property(obj, slot)
            .and_then(|v| v.as_number())
            .map(|n| n as u32)
    }

    /// `Global.prototype.value` getter (and `valueOf`).
    pub(crate) fn wasm_global_get(&mut self, g: Handle) -> Result<NanBox, ExecError> {
        let v = self
            .wasm_obj_addr(g, WASM_GLOBAL_ADDR)
            .and_then(|a| self.wasm.store.global(a))
            .map(|(_, v)| v)
            .ok_or_else(|| self.wasm_type_error("not a WebAssembly.Global"))?;
        if v.val_type() == ValType::V128 {
            return Err(self.wasm_type_error(V128_JS));
        }
        Ok(self.wasm_to_js(v))
    }

    /// `Global.prototype.value` setter.
    pub(crate) fn wasm_global_set(&mut self, g: Handle, v: NanBox) -> Result<NanBox, ExecError> {
        self.wasm_marshal(|me| me.wasm_global_set_inner(g, v))
    }

    fn wasm_global_set_inner(&mut self, g: Handle, v: NanBox) -> Result<NanBox, ExecError> {
        let addr = self
            .wasm_obj_addr(g, WASM_GLOBAL_ADDR)
            .ok_or_else(|| self.wasm_type_error("not a WebAssembly.Global"))?;
        let Some((gt, _)) = self.wasm.store.global(addr) else {
            return Err(self.wasm_type_error("not a WebAssembly.Global"));
        };
        if !gt.mutable {
            return Err(self.wasm_type_error("WebAssembly.Global is immutable"));
        }
        let val = self.js_to_wasm(v, gt.ty)?;
        self.wasm
            .store
            .set_global(addr, val)
            .map_err(|e| self.wasm_type_error(e.0))?;
        Ok(NanBox::undefined())
    }

    /// `new WebAssembly.Global({ value, mutable }, v)`.
    pub(crate) fn wasm_construct_global(&mut self, args: &[NanBox]) -> Result<NanBox, ExecError> {
        self.wasm_marshal(|me| me.wasm_construct_global_inner(args))
    }

    fn wasm_construct_global_inner(&mut self, args: &[NanBox]) -> Result<NanBox, ExecError> {
        let dh = args
            .first()
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw)
            .ok_or_else(|| {
                self.wasm_type_error("WebAssembly.Global: descriptor must be an object")
            })?;
        let mutable = self
            .realm
            .get_property(dh, "mutable")
            .is_some_and(|v| self.realm.truthy(v));
        let tv = self
            .realm
            .get_property(dh, "value")
            .unwrap_or(NanBox::undefined());
        let ts = self.coerce_to_string(tv)?;
        let ty = parse_val_type(&ts)
            .ok_or_else(|| self.wasm_type_error("WebAssembly.Global: invalid value type"))?;
        let val = self.wasm_arg_or_default(args, 1, ty)?;
        self.wasm_sync_limits();
        let addr = self
            .wasm
            .store
            .alloc_global(GlobalType { ty, mutable }, val)
            .map_err(|e| self.wasm_type_error(e.0))?;
        Ok(NanBox::handle(self.wasm_global_object(addr).to_raw()))
    }

    // ----- tables -----------------------------------------------------------

    /// The `WebAssembly.Table` for table `addr` (one object per address, live).
    fn wasm_table_object(&mut self, addr: u32) -> Handle {
        if let Some(t) = self.wasm.table_objs.get(&addr) {
            return *t;
        }
        let table = self.realm.new_object();
        self.realm
            .set_hidden_property(table, WASM_TABLE_ADDR, NanBox::number(f64::from(addr)));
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
        self.wasm.table_objs.insert(addr, table);
        table
    }

    /// `ToIndex`-style conversion of a table index / delta argument.
    fn wasm_index_arg(&mut self, v: NanBox, what: &str) -> Result<u32, ExecError> {
        let n = self.coerce_to_number(v)?;
        let n = self.realm.to_number(n);
        let n = if n.is_nan() || (n > -1.0 && n < 0.0) {
            0.0
        } else {
            n
        };
        if !(0.0..=f64::from(u32::MAX)).contains(&n) {
            return Err(self.wasm_type_error(&alloc::format!("WebAssembly.Table: invalid {what}")));
        }
        Ok(n as u32)
    }

    /// `Table.prototype.length` / `get` / `set` / `grow`, bound to `table`.
    pub(crate) fn wasm_table_native(
        &mut self,
        id: u16,
        table: Handle,
        args: &[NanBox],
    ) -> Result<NanBox, ExecError> {
        self.wasm_marshal(|me| me.wasm_table_native_inner(id, table, args))
    }

    fn wasm_table_native_inner(
        &mut self,
        id: u16,
        table: Handle,
        args: &[NanBox],
    ) -> Result<NanBox, ExecError> {
        let Some((addr, (elem, len, _))) = self
            .wasm_obj_addr(table, WASM_TABLE_ADDR)
            .and_then(|a| Some((a, self.wasm.store.table_info(a)?)))
        else {
            return Err(self.wasm_type_error("not a WebAssembly.Table"));
        };
        let arg0 = args.first().copied().unwrap_or(NanBox::undefined());
        match id {
            N_WASM_TABLE_LEN => Ok(NanBox::number(f64::from(len))),
            N_WASM_TABLE_GET => {
                let i = self.wasm_index_arg(arg0, "index")?;
                match self.wasm.store.table_get(addr, i) {
                    Some(v) => Ok(self.wasm_to_js(v)),
                    None => {
                        Err(self.wasm_range_error("WebAssembly.Table.get: index out of bounds"))
                    }
                }
            }
            N_WASM_TABLE_SET => {
                let i = self.wasm_index_arg(arg0, "index")?;
                if i >= len {
                    return Err(self.wasm_range_error("WebAssembly.Table.set: index out of bounds"));
                }
                let v = self.wasm_arg_or_default(args, 1, elem)?;
                self.wasm
                    .store
                    .table_set(addr, i, v)
                    .map_err(|e| self.wasm_range_error(e.0))?;
                Ok(NanBox::undefined())
            }
            _ => {
                let delta = self.wasm_index_arg(arg0, "delta")?;
                let init = self.wasm_arg_or_default(args, 1, elem)?;
                self.wasm_sync_limits();
                match self.wasm.store.grow_table(addr, delta, init) {
                    Some(old) => Ok(NanBox::number(f64::from(old))),
                    None => {
                        Err(self.wasm_range_error("WebAssembly.Table.grow: failed to grow table"))
                    }
                }
            }
        }
    }

    /// `new WebAssembly.Table({ element, initial, maximum? }, value?)`.
    pub(crate) fn wasm_construct_table(&mut self, args: &[NanBox]) -> Result<NanBox, ExecError> {
        self.wasm_marshal(|me| me.wasm_construct_table_inner(args))
    }

    fn wasm_construct_table_inner(&mut self, args: &[NanBox]) -> Result<NanBox, ExecError> {
        let dh = args
            .first()
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw)
            .ok_or_else(|| {
                self.wasm_type_error("WebAssembly.Table: descriptor must be an object")
            })?;
        let ev = self
            .realm
            .get_property(dh, "element")
            .unwrap_or(NanBox::undefined());
        let es = self.coerce_to_string(ev)?;
        let elem = parse_val_type(&es)
            .filter(|t| t.is_ref())
            .ok_or_else(|| self.wasm_type_error("WebAssembly.Table: invalid element type"))?;
        let iv = self
            .realm
            .get_property(dh, "initial")
            .unwrap_or(NanBox::undefined());
        if iv.is_undefined() {
            return Err(self.wasm_type_error("WebAssembly.Table: missing initial size"));
        }
        let initial = self.wasm_index_arg(iv, "initial size")?;
        let maximum = match self.realm.get_property(dh, "maximum") {
            Some(v) if !v.is_undefined() => Some(self.wasm_index_arg(v, "maximum size")?),
            _ => None,
        };
        if maximum.is_some_and(|m| m < initial) {
            return Err(self.wasm_range_error("WebAssembly.Table: initial exceeds maximum"));
        }
        let init = self.wasm_arg_or_default(args, 1, elem)?;
        self.wasm_sync_limits();
        let tt = TableType {
            elem,
            min: initial,
            max: maximum,
        };
        let addr = self
            .wasm
            .store
            .alloc_table(&tt, init)
            .map_err(|e| self.wasm_range_error(e.0))?;
        Ok(NanBox::handle(self.wasm_table_object(addr).to_raw()))
    }

    // ----- modules and instances --------------------------------------------

    /// `importObject[module][field]`, or `undefined`.
    fn wasm_import_value(
        &mut self,
        imports_obj: NanBox,
        m: &str,
        f: &str,
    ) -> Result<NanBox, ExecError> {
        let Some(ns) = imports_obj
            .as_handle()
            .map(Handle::from_raw)
            .and_then(|h| self.realm.get_property(h, m))
        else {
            return Err(
                self.wasm_type_error(&alloc::format!("import module \"{m}\" is not an object"))
            );
        };
        let Some(nh) = ns.as_handle().map(Handle::from_raw) else {
            return Err(
                self.wasm_type_error(&alloc::format!("import module \"{m}\" is not an object"))
            );
        };
        Ok(self
            .realm
            .get_property(nh, f)
            .unwrap_or(NanBox::undefined()))
    }

    /// Decodes/validates `bytes_arr` and builds a `WebAssembly.Module` object that
    /// retains the source bytes (for later instantiation), or throws.
    pub(crate) fn make_wasm_module(&mut self, bytes_arr: NanBox) -> Result<NanBox, ExecError> {
        let bytes = self
            .wasm_bytes(bytes_arr)
            .ok_or_else(|| self.wasm_type_error("invalid module source"))?;
        crate::wasm_rt::Module::decode_with_limits(&bytes, &self.realm.limits.wasm)
            .map_err(|e| self.wasm_compile_error(e.0))?;
        Ok(NanBox::handle(self.wasm_module_object(bytes_arr).to_raw()))
    }

    /// A `WebAssembly.Module` object over already-validated source bytes.
    pub(crate) fn wasm_module_object(&mut self, bytes_arr: NanBox) -> Handle {
        let module = self.realm.new_object();
        self.realm.set_property(module, WASM_BYTES, bytes_arr);
        self.realm.mark_hidden(module, WASM_BYTES);
        self.realm
            .set_hidden_property(module, WASM_IS_MODULE, NanBox::boolean(true));
        module
    }

    /// Resolves one import of `module` against the import object into a store
    /// entity (the JS API's "read the imports").
    fn wasm_resolve_import(
        &mut self,
        module: &Module,
        imp: &crate::wasm_rt::Import,
        imports_obj: NanBox,
    ) -> Result<Extern, ExecError> {
        let v = self.wasm_import_value(imports_obj, &imp.module, &imp.name)?;
        let what = |k: &str| alloc::format!("import {}.{} must be {k}", imp.module, imp.name);
        let vh = v.as_handle().map(Handle::from_raw);
        Ok(match &imp.desc {
            ImportDesc::Func(t) => {
                // An Exported Function links directly (no JS hop); any other
                // callable becomes a host function.
                if let Some(a) = self.wasm_exported_func_addr(v) {
                    Extern::Func(a)
                } else if vh.is_some_and(|h| self.is_callable(h)) {
                    let ty = module.types().get(*t as usize).cloned().unwrap_or_default();
                    let id = if let Some(id) = self.wasm.host_free.pop() {
                        self.wasm.host_fns[id as usize] = (v, ty.clone());
                        id
                    } else {
                        self.wasm.host_fns.push((v, ty.clone()));
                        (self.wasm.host_fns.len() - 1) as u32
                    };
                    Extern::Func(self.wasm.store.alloc_host_func(ty, id))
                } else {
                    return Err(self.wasm_link_error(&what("a function")));
                }
            }
            ImportDesc::Global(gt) => {
                if let Some(a) = vh.and_then(|h| self.wasm_obj_addr(h, WASM_GLOBAL_ADDR)) {
                    Extern::Global(a)
                } else {
                    // A plain value is accepted for an immutable global only,
                    // and must be a BigInt exactly for i64, a Number for the
                    // other numeric types.
                    let is_big = vh.is_some_and(|h| self.realm.is_bigint(h));
                    let ok = match gt.ty {
                        ValType::I64 => is_big,
                        ValType::I32 | ValType::F32 | ValType::F64 => v.as_number().is_some(),
                        ValType::FuncRef | ValType::ExternRef => true,
                        ValType::V128 => false,
                    };
                    if !ok {
                        return Err(self
                            .wasm_link_error(&what("a WebAssembly.Global or a matching number")));
                    }
                    if gt.mutable {
                        return Err(self.wasm_link_error(&what("a WebAssembly.Global (mutable)")));
                    }
                    let val = self.js_to_wasm(v, gt.ty)?;
                    let g = GlobalType {
                        ty: gt.ty,
                        mutable: false,
                    };
                    Extern::Global(
                        self.wasm
                            .store
                            .alloc_global(g, val)
                            .map_err(|e| self.wasm_link_error(e.0))?,
                    )
                }
            }
            ImportDesc::Memory(_) => {
                let a = vh
                    .and_then(|h| self.wasm_obj_addr(h, WASM_MEM_ADDR))
                    .ok_or_else(|| self.wasm_link_error(&what("a WebAssembly.Memory")))?;
                Extern::Memory(a)
            }
            ImportDesc::Table(_) => {
                let a = vh
                    .and_then(|h| self.wasm_obj_addr(h, WASM_TABLE_ADDR))
                    .ok_or_else(|| self.wasm_link_error(&what("a WebAssembly.Table")))?;
                Extern::Table(a)
            }
        })
    }

    /// Builds an instance object (`{ exports: {…} }`) from module `bytes_arr`
    /// and an optional import object: resolves every import into the shared
    /// store (Exported Functions, `WebAssembly.Global`/`Memory`/`Table` objects
    /// link by address), instantiates the module once (segments, start
    /// function) and wraps its exports as live objects. Shared by
    /// `WebAssembly.instantiate` and `new WebAssembly.Instance`.
    pub(crate) fn build_wasm_instance(
        &mut self,
        bytes_arr: NanBox,
        imports_obj: NanBox,
    ) -> Result<NanBox, ExecError> {
        self.wasm_marshal(|me| me.build_wasm_instance_inner(bytes_arr, imports_obj))
    }

    fn build_wasm_instance_inner(
        &mut self,
        bytes_arr: NanBox,
        imports_obj: NanBox,
    ) -> Result<NanBox, ExecError> {
        let bytes = self
            .wasm_bytes(bytes_arr)
            .ok_or_else(|| self.wasm_type_error("invalid module source"))?;
        let module = Module::decode_with_limits(&bytes, &self.realm.limits.wasm)
            .map_err(|e| self.wasm_compile_error(e.0))?;
        let module = Rc::new(module);
        if !module.imports().is_empty() && imports_obj.as_handle().is_none() {
            return Err(self.wasm_type_error("an import object is required"));
        }
        self.wasm_sync_limits();
        let mut externs = Vec::with_capacity(module.imports().len());
        for imp in module.imports() {
            externs.push(self.wasm_resolve_import(&module, imp, imports_obj)?);
        }
        let m2 = module.clone();
        let inst = match self
            .wasm_run(|store, host| Ok(store.instantiate_reentrant(m2, &externs, host)))?
        {
            Ok(Ok(i)) => i,
            Ok(Err(InstantiateError::Link(e))) => return Err(self.wasm_link_error(e.0)),
            Ok(Err(InstantiateError::Trap(e))) | Err(e) => {
                return Err(self.wasm_runtime_error(e.0));
            }
        };

        let exports = self.realm.new_object();
        for ex in module.exports() {
            let Some(ext) = self.wasm.store.export(inst, &ex.name) else {
                continue;
            };
            let h = match ext {
                Extern::Func(a) => self.wasm_func_object(a),
                Extern::Global(a) => self.wasm_global_object(a),
                Extern::Memory(a) => self.wasm_memory_object(a),
                Extern::Table(a) => self.wasm_table_object(a),
            };
            self.realm
                .set_property(exports, &ex.name, NanBox::handle(h.to_raw()));
        }
        let instance = self.realm.new_object();
        self.realm
            .set_property(instance, "exports", NanBox::handle(exports.to_raw()));
        // A (non-enumerable) marker so `instance instanceof WebAssembly.Instance`
        // matches, like the other `WebAssembly.*` boundary objects.
        self.realm
            .set_hidden_property(instance, WASM_INSTANCE_ID, NanBox::number(f64::from(inst)));
        Ok(NanBox::handle(instance.to_raw()))
    }

    // ----- streaming --------------------------------------------------------

    /// `WebAssembly.compileStreaming(source)` / `instantiateStreaming(source,
    /// importObject)`: `source` is a `Response` or a promise of one. The
    /// engine has no `fetch`, so a `Response` is recognized by its shape (the
    /// members the JS API's streaming algorithm reads): `status`/`ok`,
    /// `bodyUsed`, `headers.get("Content-Type")` (which must be
    /// `application/wasm`) and `arrayBuffer()`. Returns the result promise:
    /// a `Module`, or `{ module, instance }`.
    pub(crate) fn wasm_streaming(
        &mut self,
        instantiate: bool,
        source: NanBox,
        imports: NanBox,
    ) -> NanBox {
        let data = self.realm.new_object();
        self.realm
            .set_hidden_property(data, WASM_STREAM_MODE, NanBox::boolean(instantiate));
        self.realm
            .set_hidden_property(data, WASM_STREAM_IMPORTS, imports);
        let p0 = self.promise_resolve(source);
        let on_response = self.realm.new_bound_native(N_WASM_STREAM_RESPONSE, data);
        let p = self.register_then(
            p0,
            NanBox::handle(on_response.to_raw()),
            NanBox::undefined(),
            false,
        );
        NanBox::handle(p.to_raw())
    }

    /// The reactions of the streaming chain: `N_WASM_STREAM_RESPONSE` checks
    /// the `Response` and reads its body; `N_WASM_STREAM_BYTES` compiles (and
    /// instantiates) the bytes. A throw rejects the result promise.
    pub(crate) fn wasm_stream_step(
        &mut self,
        id: u16,
        data: Handle,
        args: &[NanBox],
    ) -> Result<NanBox, ExecError> {
        let v = args.first().copied().unwrap_or(NanBox::undefined());
        if id == N_WASM_STREAM_RESPONSE {
            let resp = v
                .as_handle()
                .map(Handle::from_raw)
                .filter(|h| !self.realm.is_promise(*h))
                .ok_or_else(|| {
                    self.wasm_type_error("WebAssembly streaming: source is not a Response")
                })?;
            let status = self.read_member(resp, "status")?;
            let ok = self.read_member(resp, "ok")?;
            let bad_status = match status.as_number() {
                Some(s) => !(200.0..=299.0).contains(&s),
                None => ok.as_boolean() == Some(false),
            };
            if bad_status {
                return Err(self.wasm_type_error("WebAssembly streaming: HTTP status is not ok"));
            }
            let used = self.read_member(resp, "bodyUsed")?;
            if self.realm.truthy(used) {
                return Err(self.wasm_type_error("WebAssembly streaming: body already used"));
            }
            let headers = self.read_member(resp, "headers")?;
            if let Some(hh) = headers.as_handle().map(Handle::from_raw) {
                let get = self.read_member(hh, "get")?;
                if self.is_callable_value(get) {
                    let name = self.new_str("Content-Type");
                    let ct = self.call_with_this(get, headers, &[name])?;
                    let ct = if ct.is_null() || ct.is_undefined() {
                        String::new()
                    } else {
                        self.coerce_to_string(ct)?
                    };
                    if !ct
                        .trim_matches(|c| c == ' ' || c == '\t')
                        .eq_ignore_ascii_case("application/wasm")
                    {
                        return Err(self.wasm_type_error(
                            "WebAssembly streaming: Content-Type must be application/wasm",
                        ));
                    }
                }
            }
            let read = self.read_member(resp, "arrayBuffer")?;
            if !self.is_callable_value(read) {
                return Err(self.wasm_type_error("WebAssembly streaming: source is not a Response"));
            }
            let body = self.call_with_this(read, v, &[])?;
            let q = self.promise_resolve(body);
            let on_bytes = self.realm.new_bound_native(N_WASM_STREAM_BYTES, data);
            let p = self.register_then(
                q,
                NanBox::handle(on_bytes.to_raw()),
                NanBox::undefined(),
                false,
            );
            return Ok(NanBox::handle(p.to_raw()));
        }
        let instantiate = self
            .realm
            .get_property(data, WASM_STREAM_MODE)
            .and_then(NanBox::as_boolean)
            .unwrap_or(false);
        if !instantiate {
            return self.make_wasm_module(v);
        }
        let imports = self
            .realm
            .get_property(data, WASM_STREAM_IMPORTS)
            .unwrap_or(NanBox::undefined());
        let module = self.make_wasm_module(v)?;
        let instance = self.build_wasm_instance(v, imports)?;
        let result = self.realm.new_object();
        self.realm.set_property(result, "module", module);
        self.realm.set_property(result, "instance", instance);
        Ok(NanBox::handle(result.to_raw()))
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
