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
    Extern, Family, FuncType, GlobalType, HeapType, ImportDesc, InstantiateError, Module, Store,
    TableType, Val, ValType, WasmRtError, anyref,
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
/// Hidden slot on a `WebAssembly.Memory`'s `ArrayBuffer`/`SharedArrayBuffer`:
/// the memory object. Its presence is the buffer's `[[ArrayBufferDetachKey]]`
/// of `"WebAssembly.Memory"` (JS cannot detach or transfer it), and routes
/// `resize`/`grow` of a resizable one to `memory.grow`.
pub(super) const WASM_BUFFER_MEMORY: &str = "\u{0}wbufmem";
/// Hidden slots on a streaming reaction's data: instantiate (vs compile), and
/// the import object.
const WASM_STREAM_MODE: &str = "\u{0}wsmode";
const WASM_STREAM_IMPORTS: &str = "\u{0}wsimports";

/// The JS API's refusal to marshal a `v128` (or an `exnref`).
const V128_JS: &str = "a v128 or exnref value cannot be passed between JavaScript and WebAssembly";

/// Hidden slot of a `WebAssembly.Tag`: its store address.
const WASM_TAG_ADDR: &str = "\u{0}tagaddr";
/// Hidden slots of a `WebAssembly.Module` (and of a streaming reaction's
/// data) recording its compile options: JS String Builtins enabled, and
/// the imported string constants' module name.
const WASM_OPT_JS_STRING: &str = "\u{0}wjsstr";
const WASM_OPT_STR_CONSTS: &str = "\u{0}wstrconst";

/// The JS String Builtins (`wasm:js-string`), in a fixed order (a builtin's
/// host function carries its index here).
const JS_STRING_BUILTINS: [&str; 13] = [
    "test",
    "cast",
    "fromCharCodeArray",
    "intoCharCodeArray",
    "fromCharCode",
    "fromCodePoint",
    "charCodeAt",
    "codePointAt",
    "length",
    "concat",
    "substring",
    "equals",
    "compare",
];

/// A module's compile options (`WebAssembly.compile(bytes, options)`).
#[derive(Clone, Default)]
pub(crate) struct WasmCompileOpts {
    /// `builtins` includes `"js-string"`.
    js_string: bool,
    /// `importedStringConstants`.
    string_consts: Option<String>,
}

impl WasmCompileOpts {
    /// Whether `imp` is provided by the engine (a builtin or a string
    /// constant) rather than read from the import object.
    fn provides(&self, imp: &crate::wasm_rt::Import) -> bool {
        (self.js_string && imp.module == "wasm:js-string")
            || self.string_consts.as_deref() == Some(imp.module.as_str())
    }
}

/// Hidden slot of a `WebAssembly.Suspending`: the function it wraps.
const WASM_SUSPENDING_FN: &str = "\u{0}wsuspfn";
/// Hidden slots of a JSPI resume reaction's state: the suspended
/// activation's id and the promise its promising call returned.
const WASM_JSPI_CONT: &str = "\u{0}wjspicont";
const WASM_JSPI_PROMISE: &str = "\u{0}wjspipromise";

/// Hidden slot of a GC object's JS object: its store address.
const WASM_OBJ_ADDR: &str = "\u{0}gcobjaddr";
/// Hidden slot of a `WebAssembly.Exception`: its store address.
const WASM_EXN_ADDR: &str = "\u{0}exnaddr";

/// Whether a value type never crosses the JS boundary (`v128`, and every
/// type matching `exnref`: `(ref exn)`, `nullexnref` too).
fn js_opaque(t: ValType) -> bool {
    match t {
        ValType::V128 => true,
        ValType::Ref(rt) => rt.heap.family() == Family::Exn,
        _ => false,
    }
}

/// Whether a function type mentions a type that cannot cross the JS
/// boundary (such a function is not callable from or into JS).
fn has_v128(ty: &FuncType) -> bool {
    ty.params.iter().chain(&ty.results).any(|t| js_opaque(*t))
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
    /// The `WebAssembly.Tag` of each JS-visible tag, by address.
    tag_objs: BTreeMap<u32, Handle>,
    /// The `WebAssembly.Exception` of each JS-visible exception, by address.
    exn_objs: BTreeMap<u32, Handle>,
    /// The JS object standing for each JS-visible GC object (struct or
    /// array), by store address.
    obj_wrappers: BTreeMap<u32, Handle>,
    /// `WebAssembly.JSTag`'s address: the tag of a JS value thrown through
    /// wasm (its one `externref` parameter is the value).
    js_tag: u32,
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
    /// The proxy handler shared by every GC object's JS object (made on
    /// first use; always a GC root).
    gc_handler: Option<Handle>,
    /// JS Promise Integration: the suspended activations, by id (`None`
    /// when the id is free), and the free ids.
    conts: Vec<Option<alloc::boxed::Box<crate::wasm_rt::Suspended>>>,
    cont_free: Vec<u32>,
    /// For each wasm call in flight, innermost last: whether it is a
    /// promising call's activation (the only kind a `Suspending` import may
    /// suspend: any other — or JS frames in between — is a `SuspendError`).
    jspi: Vec<bool>,
    /// The next `wasm_run` is a promising call's activation.
    promising_next: bool,
    /// The promise a `Suspending` import just suspended its activation on.
    suspend_on: Option<Handle>,
}

impl WasmState {
    pub(crate) fn new(limits: crate::limits::WasmLimits) -> Self {
        let mut store = Store::new(limits);
        let js_tag = store
            .alloc_tag(FuncType {
                params: alloc::vec![ValType::EXTERNREF],
                results: Vec::new(),
            })
            .unwrap_or(0);
        WasmState {
            store,
            mem_objs: BTreeMap::new(),
            table_objs: BTreeMap::new(),
            global_objs: BTreeMap::new(),
            tag_objs: BTreeMap::new(),
            exn_objs: BTreeMap::new(),
            obj_wrappers: BTreeMap::new(),
            js_tag,
            func_objs: BTreeMap::new(),
            host_fns: Vec::new(),
            host_free: Vec::new(),
            externs: Vec::new(),
            extern_free: Vec::new(),
            extern_sweep_at: 1024,
            lent: Vec::new(),
            depth: 0,
            marshaling: 0,
            gc_handler: None,
            conts: Vec::new(),
            cont_free: Vec::new(),
            jspi: Vec::new(),
            promising_next: false,
            suspend_on: None,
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
        out.extend(self.gc_handler);
        if !self.busy() {
            return;
        }
        out.extend(self.mem_objs.values().copied());
        out.extend(self.table_objs.values().copied());
        out.extend(self.global_objs.values().copied());
        out.extend(self.func_objs.values().copied());
        out.extend(self.tag_objs.values().copied());
        out.extend(self.exn_objs.values().copied());
        out.extend(self.obj_wrappers.values().copied());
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

    /// Whether a wasm call is in flight (so the store is not idle) — or
    /// suspended (JS Promise Integration): a suspended activation's stack
    /// holds references the store's tracer cannot see, so nothing in the
    /// store is collected while one waits.
    pub(crate) fn busy(&self) -> bool {
        self.depth != 0 || self.marshaling != 0 || self.conts.len() != self.cont_free.len()
    }

    /// Linear-memory bytes the store holds itself (memories JS can see keep
    /// theirs in their `ArrayBuffer`s while wasm is idle).
    pub(crate) fn store_memory_bytes(&self) -> usize {
        self.store.stats().memory_bytes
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
                        Extern::Tag(a) => (&w.tag_objs, a),
                    };
                    if let Some(h) = map.get(&a) {
                        extra.push(*h);
                    }
                    return;
                }
                Reached::HostFunc(id) => w.host_fns.get(id as usize).map(|f| f.0),
                Reached::ExternRef(t) => w.externs.get(t as usize).copied(),
                Reached::Exn(a) => {
                    if let Some(h) = w.exn_objs.get(&a) {
                        extra.push(*h);
                    }
                    return;
                }
                Reached::Obj(a) => {
                    if let Some(h) = w.obj_wrappers.get(&a) {
                        extra.push(*h);
                    }
                    return;
                }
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
            (&w.tag_objs, Extern::Tag),
        ];
        // `WebAssembly.JSTag` is never collected.
        if !reach.contains(Extern::Tag(w.js_tag)) {
            w.store.reach_from(reach, Extern::Tag(w.js_tag), &mut found);
        }
        for (map, kind) in maps {
            for (a, h) in map {
                let e = kind(*a);
                if live.contains(h) && !reach.contains(e) {
                    w.store.reach_from(reach, e, &mut found);
                }
            }
        }
        for (a, h) in &w.exn_objs {
            if live.contains(h) && !reach.contains_exn(*a) {
                w.store.reach_from_exn(reach, *a, &mut found);
            }
        }
        for (a, h) in &w.obj_wrappers {
            if live.contains(h) && !reach.contains_obj(*a) {
                w.store.reach_from_obj(reach, *a, &mut found);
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
            &mut w.tag_objs,
            &mut w.exn_objs,
            &mut w.obj_wrappers,
        ] {
            map.retain(|_, h| live.contains(h));
        }
        w.sweep_externs();
    }
}

/// The abstract heap types: `(heap, text name, JS API shorthand of the
/// nullable reference)`. The shorthands beyond the JS API's `funcref` /
/// `externref` are the GC and exception-handling proposals' (V8's
/// spellings).
const ABSTRACT_HEAPS: [(HeapType, &str, &str); 12] = [
    (HeapType::Func, "func", "funcref"),
    (HeapType::Extern, "extern", "externref"),
    (HeapType::Any, "any", "anyref"),
    (HeapType::Eq, "eq", "eqref"),
    (HeapType::I31, "i31", "i31ref"),
    (HeapType::Struct, "struct", "structref"),
    (HeapType::Array, "array", "arrayref"),
    (HeapType::Exn, "exn", "exnref"),
    (HeapType::None, "none", "nullref"),
    (HeapType::NoFunc, "nofunc", "nullfuncref"),
    (HeapType::NoExtern, "noextern", "nullexternref"),
    (HeapType::NoExn, "noexn", "nullexnref"),
];

/// The JS API's name of a value type (type reflection): the numeric types
/// by name, a nullable abstract reference by its shorthand (`"funcref"`,
/// `"eqref"`, `"nullref"`, …), any other reference in the text format —
/// `"(ref func)"`, `"(ref null 3)"` (a concrete type by its index: in the
/// module for `Module.exports`/`imports`, the store's canonical type id for
/// a live function, table, global or tag), as V8 spells them.
fn val_type_name(t: ValType) -> String {
    let s = match t {
        ValType::I32 => "i32",
        ValType::I64 => "i64",
        ValType::F32 => "f32",
        ValType::F64 => "f64",
        ValType::V128 => "v128",
        ValType::Ref(rt) => {
            let abs = ABSTRACT_HEAPS.iter().find(|(h, ..)| *h == rt.heap);
            return match (abs, rt.nullable) {
                (Some(&(_, _, short)), true) => String::from(short),
                (Some(&(_, name, _)), false) => alloc::format!("(ref {name})"),
                (None, nullable) => {
                    let null = if nullable { "null " } else { "" };
                    let i = rt.heap.def_index().unwrap_or(0);
                    alloc::format!("(ref {null}{i})")
                }
            };
        }
    };
    String::from(s)
}

/// Parses a JS API value-type string: a numeric type (`"v128"` included —
/// callers that cannot hold one reject it), a nullable abstract reference
/// shorthand (`"anyfunc"` is the legacy `funcref`), or an abstract
/// reference in the text format, `"(ref null? <heap>)"`. A concrete
/// `(ref $t)` has no meaning outside a module, so it is not accepted.
fn parse_val_type(s: &str) -> Option<ValType> {
    use crate::wasm_rt::RefType;
    Some(match s {
        "i32" => ValType::I32,
        "i64" => ValType::I64,
        "f32" => ValType::F32,
        "f64" => ValType::F64,
        "v128" => ValType::V128,
        "anyfunc" => ValType::FUNCREF,
        _ => {
            if let Some(&(h, ..)) = ABSTRACT_HEAPS.iter().find(|(.., short)| *short == s) {
                return Some(ValType::Ref(RefType::null(h)));
            }
            let inner = s.strip_prefix('(')?.strip_suffix(')')?;
            let mut words = inner.split_ascii_whitespace();
            if words.next()? != "ref" {
                return None;
            }
            let mut heap = words.next()?;
            let nullable = heap == "null";
            if nullable {
                heap = words.next()?;
            }
            if words.next().is_some() {
                return None;
            }
            let &(h, ..) = ABSTRACT_HEAPS.iter().find(|(_, name, _)| *name == heap)?;
            ValType::Ref(RefType { nullable, heap: h })
        }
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

    /// The Exported Function for function address `addr` (one per address,
    /// so identity is stable while the function lives). Its `name` is the
    /// function's index in its defining module (a host function's: its host
    /// index), its `length` the parameter count.
    fn wasm_func_object(&mut self, addr: u32) -> Handle {
        if let Some(f) = self.wasm.func_objs.get(&addr) {
            return *f;
        }
        let data = self.realm.new_object();
        self.realm
            .set_hidden_property(data, WASM_FUNC_ADDR, NanBox::number(f64::from(addr)));
        let f = self.realm.new_bound_native(N_WASM_CALL, data);
        let st = &self.wasm.store;
        let index = st.func_index(addr).or_else(|| st.host_func_id(addr));
        let arity = st.func_type(addr).map_or(0, |t| t.params.len() as u32);
        let name = alloc::format!("{}", index.unwrap_or(addr));
        self.install_fn_name_length(f, &name, arity);
        // Type reflection: every Exported Function is a `WebAssembly.Function`.
        if let Some(proto) = self.wasm_interface_proto("Function") {
            self.realm.set_object_proto(f, Some(proto));
        }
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
            Val::ExternRef(Some(t)) | Val::AnyRef(Some(t)) => match t & anyref::TAG {
                anyref::I31 => NanBox::number(f64::from(((t as u32) << 1) as i32 >> 1)),
                anyref::OBJ => NanBox::handle(self.wasm_gc_object(t as u32).to_raw()),
                tag => {
                    let tok = if tag == anyref::HOST {
                        t & !anyref::TAG
                    } else {
                        t
                    };
                    self.wasm
                        .externs
                        .get(tok as usize)
                        .copied()
                        .unwrap_or(NanBox::undefined())
                }
            },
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
            ValType::Ref(rt) => {
                if v.is_null() {
                    if !rt.nullable {
                        return Err(self
                            .wasm_type_error("null is not a value of a non-null reference type"));
                    }
                    return Ok(Val::default_of(t));
                }
                if rt.heap == rt.heap.bottom() {
                    // (Only null is a value of a bottom type.)
                    return Err(self.wasm_type_error("only null is a value of this type"));
                }
                match rt.heap.family() {
                    Family::Exn => return Err(self.wasm_type_error(V128_JS)),
                    // (A GC object passed as `externref` is externalized.)
                    Family::Extern => match self.wasm_gc_object_of(v) {
                        Some(a) => Val::ExternRef(Some(anyref::OBJ | u64::from(a))),
                        None => Val::ExternRef(Some(self.wasm_extern_token(v))),
                    },
                    Family::Func => {
                        let a = self.wasm_exported_func_addr(v).ok_or_else(|| {
                            self.wasm_type_error(
                                "funcref value must be null or an exported function",
                            )
                        })?;
                        if let HeapType::DefFunc(id) = rt.heap
                            && !self.wasm.store.func_has_type(a, id)
                        {
                            return Err(self.wasm_type_error("function has the wrong type"));
                        }
                        Val::FuncRef(Some(a))
                    }
                    Family::Any => self.wasm_js_to_anyref(v, rt.heap)?,
                }
            }
        })
    }

    /// `ToWebAssemblyValue` for a non-null JS value and an internal
    /// (`anyref`-hierarchy) heap type: an integral Number in the 31-bit
    /// range is an `i31`; any other value (for `any` only) enters as a host
    /// reference, as `any.convert_extern` would make it.
    fn wasm_js_to_anyref(&mut self, v: NanBox, heap: HeapType) -> Result<Val, ExecError> {
        if let Some(a) = self.wasm_gc_object_of(v) {
            let bits = anyref::OBJ | u64::from(a);
            let val = Val::AnyRef(Some(bits));
            if self
                .wasm
                .store
                .val_fits_pub(val, ValType::Ref(crate::wasm_rt::RefType::non_null(heap)))
            {
                return Ok(val);
            }
            return Err(self.wasm_type_error("value is not of the expected reference type"));
        }
        if matches!(heap, HeapType::Any | HeapType::Eq | HeapType::I31)
            && let Some(n) = v.as_number()
            && crate::common::FloatExt::fract(n) == 0.0
            && (-1_073_741_824.0..=1_073_741_823.0).contains(&n)
        {
            return Ok(Val::AnyRef(Some(anyref::i31(n as i32 as u32))));
        }
        if heap == HeapType::Any {
            let token = self.wasm_extern_token(v);
            return Ok(Val::AnyRef(Some(anyref::internalize(token))));
        }
        Err(self.wasm_type_error("value is not of the expected reference type"))
    }

    /// The JS object for GC object `a` (one per address): an opaque exotic
    /// object without a prototype or properties, per the GC JS API — a
    /// proxy over a frozen, prototype-less target whose handler throws a
    /// `TypeError` on every write, `delete`, `defineProperty`,
    /// `preventExtensions` (so `seal`/`freeze` too) and `setPrototypeOf`,
    /// in sloppy code as well. Reads find nothing; it is not extensible.
    fn wasm_gc_object(&mut self, a: u32) -> Handle {
        if let Some(h) = self.wasm.obj_wrappers.get(&a) {
            return *h;
        }
        let target = self.realm.new_object_with_proto(None);
        self.realm
            .set_hidden_property(target, WASM_OBJ_ADDR, NanBox::number(f64::from(a)));
        self.realm.freeze_object(target);
        let handler = self.wasm_gc_handler();
        let o = self.realm.new_proxy(target, handler);
        self.wasm.obj_wrappers.insert(a, o);
        o
    }

    /// The proxy handler of GC objects' JS objects (see
    /// [`wasm_gc_object`](Self::wasm_gc_object)).
    fn wasm_gc_handler(&mut self) -> Handle {
        if let Some(h) = self.wasm.gc_handler {
            return h;
        }
        let h = self.realm.new_object_with_proto(None);
        for trap in [
            "set",
            "deleteProperty",
            "defineProperty",
            "preventExtensions",
            "setPrototypeOf",
        ] {
            let f = self.realm.new_bound_native(N_WASM_GC_TRAP, h);
            self.realm.set_property(h, trap, NanBox::handle(f.to_raw()));
        }
        self.realm.freeze_object(h);
        self.wasm.gc_handler = Some(h);
        h
    }

    /// The GC object behind `v` if it is one's JS object.
    fn wasm_gc_object_of(&self, v: NanBox) -> Option<u32> {
        let h = Handle::from_raw(v.as_handle()?);
        let (target, _) = self.realm.proxy_at(h)?;
        let a = self.wasm_obj_addr(target, WASM_OBJ_ADDR)?;
        (self.wasm.obj_wrappers.get(&a) == Some(&h)).then_some(a)
    }

    /// `ToBigInt64`: a `BigInt` (or boolean / numeric string) wrapped to 64
    /// bits; a Number is a `TypeError`, as in `ToBigInt`.
    fn wasm_to_bigint64(&mut self, v: NanBox) -> Result<i64, ExecError> {
        Ok(self.coerce_to_bigint(v)?.to_u64_wrapping() as i64)
    }

    /// `DefaultValue(t)`: zero, `ref.null func`, or — for `externref` — the
    /// JS `undefined` (the JS API's default for a missing argument).
    ///
    /// A non-nullable reference type has no default (a `TypeError`), except
    /// `(ref extern)`, which takes `undefined` as the nullable one does.
    fn wasm_default_value(&mut self, t: ValType) -> Result<Val, ExecError> {
        match t {
            ValType::Ref(rt) if rt.heap == HeapType::Extern => Ok(Val::ExternRef(Some(
                self.wasm_extern_token(NanBox::undefined()),
            ))),
            ValType::Ref(rt) if !rt.nullable => {
                Err(self.wasm_type_error("a value is required for a non-nullable reference type"))
            }
            _ => Ok(Val::default_of(t)),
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
            _ => self.wasm_default_value(t),
        }
    }

    /// `args[i]` converted to `t` when it is passed at all (an explicit
    /// `undefined` included), `DefaultValue(t)` when it is missing — the
    /// `Table` operations' optional `value`.
    fn wasm_arg_or_default_present(
        &mut self,
        args: &[NanBox],
        i: usize,
        t: ValType,
    ) -> Result<Val, ExecError> {
        match args.get(i) {
            Some(v) => self.js_to_wasm(*v, t),
            None => self.wasm_default_value(t),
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
        let promising = core::mem::take(&mut self.wasm.promising_next);
        self.wasm.jspi.push(promising);
        let mut thrown: Option<ExecError> = None;
        let result = {
            let me: &mut Self = self;
            let mut host = |id: usize, wargs: &[Val], store: &mut Store<Rc<Module>>| {
                // Shared-memory waits, notifies and scheduling points.
                if let Some(r) = me.wasm_atomic_host(id, wargs, store) {
                    return r.map_err(|e| {
                        thrown = Some(e);
                        WasmRtError("host import threw")
                    });
                }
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
                match r {
                    // A `Suspending` import suspends its activation on the
                    // promise it made (JS Promise Integration).
                    Ok(_) if me.wasm.suspend_on.is_some() => {
                        Err(WasmRtError(crate::wasm_rt::SUSPEND))
                    }
                    Ok(v) => Ok(v),
                    // A JS exception continues as a wasm exception (wasm
                    // may catch it; uncaught, it comes back out as itself).
                    Err(ExecError::Throw(v)) => {
                        let exn = me.wasm_exn_of_js(store, v);
                        Err(store.raise(exn))
                    }
                    Err(e) => {
                        thrown = Some(e);
                        Err(WasmRtError("host import threw"))
                    }
                }
            };
            f(&mut store, &mut host)
        };
        self.wasm.jspi.pop();
        self.wasm.depth -= 1;
        self.wasm_mem_return_all(&mut store);
        // Linear memory the call created or grew is memory pressure the
        // collector's allocation count does not see.
        let grown = store.take_memory_allocated();
        if grown != 0 {
            self.realm.adjust_external_memory(grown as isize);
        }
        self.wasm.store = store;
        if let Some(e) = thrown {
            return Err(e);
        }
        Ok(result)
    }

    /// The threads proposal's host side: `memory.atomic.wait`/`notify` on a
    /// shared memory and the interpreter's scheduling points
    /// ([`HOST_ATOMIC_WAIT`](crate::wasm_rt::HOST_ATOMIC_WAIT), …), served by
    /// the `$262.agent` pool — the same waiter lists `Atomics.wait`/`notify`
    /// use, keyed by the memory's Shared Data Block and byte index, so wasm
    /// and JS on any agent wake each other. Without a pool (one agent) a wait
    /// times out at once and a notify wakes nobody. `None` for other ids.
    fn wasm_atomic_host(
        &mut self,
        id: usize,
        wargs: &[Val],
        store: &mut Store<Rc<Module>>,
    ) -> Option<Result<Vec<Val>, ExecError>> {
        use crate::wasm_rt::{HOST_ATOMIC_NOTIFY, HOST_ATOMIC_WAIT, HOST_ATOMIC_YIELD};
        if !matches!(
            id,
            HOST_ATOMIC_WAIT | HOST_ATOMIC_NOTIFY | HOST_ATOMIC_YIELD
        ) {
            return None;
        }
        #[cfg(feature = "std")]
        if let Some(pool) = self.agent.pool.clone() {
            let arg = |i: usize| match wargs.get(i) {
                Some(Val::I32(v)) => i64::from(*v as u32),
                Some(Val::I64(v)) => *v,
                _ => 0,
            };
            let block = store.memory_shared_block(arg(0) as u32);
            let key = block.as_ref().map(super::agent_pool::block_id);
            let ea = arg(1) as usize;
            return Some(match (id, key) {
                (HOST_ATOMIC_YIELD, _) => self.agent_tick().map(|()| Vec::new()),
                (HOST_ATOMIC_NOTIFY, Some(k)) => {
                    let n = pool.notify(k, ea, arg(2) as f64);
                    Ok(alloc::vec![Val::I32(n as i32)])
                }
                (HOST_ATOMIC_WAIT, Some(k)) => {
                    let ns = arg(2);
                    let ms = if ns < 0 {
                        f64::INFINITY
                    } else {
                        ns as f64 / 1e6
                    };
                    // The interpreter's value check, repeated under the
                    // waiter-list lock (another thread may have stored and
                    // notified since): 1, "not-equal", when it now fails.
                    let (expected, size) = (arg(3) as u64, arg(4) as usize);
                    let still = || {
                        block
                            .as_ref()
                            .and_then(|b| b.atomic_load(ea, size))
                            .is_some_and(|v| v == expected)
                    };
                    match pool.wait(self.agent.id, k, ea, ms, still) {
                        None => Ok(alloc::vec![Val::I32(1)]),
                        Some((outcome, elapsed)) => {
                            self.virtual_now += elapsed;
                            Ok(alloc::vec![Val::I32(match outcome {
                                super::agent_pool::WaitOutcome::Ok => 0,
                                super::agent_pool::WaitOutcome::TimedOut => 2,
                            })])
                        }
                    }
                }
                _ => Ok(crate::wasm_rt::lone_agent_atomic(id).unwrap_or_default()),
            });
        }
        let _ = (wargs, store);
        Some(Ok(crate::wasm_rt::lone_agent_atomic(id).unwrap_or_default()))
    }

    /// Calls the JS function behind host function `id` with wasm arguments,
    /// converting its result(s) back (an array-like for multiple results).
    fn wasm_call_import(&mut self, id: usize, wargs: &[Val]) -> Result<Vec<Val>, ExecError> {
        let Some((func, ty)) = self.wasm.host_fns.get(id).cloned() else {
            return Err(self.wasm_runtime_error("missing host function for import"));
        };
        // A JS String Builtin (its "callable" is its index).
        if let Some(n) = func.as_number() {
            return self.wasm_js_string_builtin(n as usize, wargs);
        }
        if has_v128(&ty) {
            return Err(self.wasm_type_error(V128_JS));
        }
        let nbargs: Vec<NanBox> = wargs.iter().map(|v| self.wasm_to_js(*v)).collect();
        // A `WebAssembly.Suspending` import: only the activation of a
        // promising call, with no JS frames in between, may suspend; it
        // calls the function and suspends on its result as a promise
        // (`wasm_run`'s host sees `suspend_on`).
        if let Some(f) = self.wasm_suspending_fn(func) {
            if self.wasm.jspi.last() != Some(&true) {
                let m = self.new_str("WebAssembly: cannot suspend without a promising call");
                return Err(ExecError::Throw(
                    self.make_error(N_WASM_SUSPEND_ERROR, Some(m)),
                ));
            }
            let r = self.call(f, &nbargs)?;
            let p = self.promise_resolve(r);
            self.wasm.suspend_on = Some(p);
            return Ok(Vec::new());
        }
        let r = self.call(func, &nbargs)?;
        self.wasm_import_results(r, &ty.results)
    }

    /// An import's JS result converted to its wasm result types (an
    /// iterable for several results, iterated fully first).
    fn wasm_import_results(
        &mut self,
        r: NanBox,
        results: &[ValType],
    ) -> Result<Vec<Val>, ExecError> {
        let ty = FuncType {
            params: Vec::new(),
            results: results.to_vec(),
        };
        match ty.results.len() {
            0 => Ok(Vec::new()),
            1 => Ok(alloc::vec![self.js_to_wasm(r, ty.results[0])?]),
            n => {
                // Iterate the result fully first, then convert each value.
                let vals = self.wasm_sequence(r, "an import's results")?;
                if vals.len() != n {
                    return Err(self.wasm_type_error("import returned the wrong number of results"));
                }
                let mut out = Vec::with_capacity(n);
                for (v, t) in vals.into_iter().zip(&ty.results) {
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
            .map_err(|e| self.wasm_trap_to_js(&e))?;
        Ok(self.wasm_results_to_js(&results))
    }

    /// A function's results as one JS value: `undefined`, the value, or an
    /// array of them.
    fn wasm_results_to_js(&mut self, results: &[Val]) -> NanBox {
        match results.len() {
            0 => NanBox::undefined(),
            1 => self.wasm_to_js(results[0]),
            _ => {
                let vals: Vec<NanBox> = results.iter().map(|v| self.wasm_to_js(*v)).collect();
                NanBox::handle(self.realm.new_array(vals).to_raw())
            }
        }
    }

    // ----- JS Promise Integration -------------------------------------------

    /// The function a `WebAssembly.Suspending` object wraps, if `v` is one.
    fn wasm_suspending_fn(&self, v: NanBox) -> Option<NanBox> {
        let h = Handle::from_raw(v.as_handle()?);
        self.realm.get_property(h, WASM_SUSPENDING_FN)
    }

    /// `new WebAssembly.Suspending(f)`: marks callable `f` as an import that
    /// suspends its wasm caller until the promise it returns settles.
    fn wasm_construct_suspending(&mut self, f: NanBox) -> Result<NanBox, ExecError> {
        if !f
            .as_handle()
            .is_some_and(|h| self.is_callable(Handle::from_raw(h)))
        {
            return Err(self.wasm_type_error("WebAssembly.Suspending: argument must be a function"));
        }
        let proto = self.wasm_interface_proto("Suspending");
        let o = self.realm.new_object_with_proto(proto);
        self.realm.set_hidden_property(o, WASM_SUSPENDING_FN, f);
        Ok(NanBox::handle(o.to_raw()))
    }

    /// `WebAssembly.promising(f)`: a function that runs Exported Function
    /// `f` as a suspendable activation and returns a promise of its result.
    pub(crate) fn wasm_promising(&mut self, f: NanBox) -> Result<NanBox, ExecError> {
        let Some(addr) = self.wasm_exported_func_addr(f) else {
            return Err(self.wasm_type_error(
                "WebAssembly.promising: argument must be a WebAssembly exported function",
            ));
        };
        let data = self.realm.new_object();
        self.realm
            .set_hidden_property(data, WASM_FUNC_ADDR, NanBox::number(f64::from(addr)));
        let w = self.realm.new_bound_native(N_WASM_PROMISING_CALL, data);
        // A plain built-in (not an Exported Function): the JSPI spec's
        // `CreateBuiltinFunction(builder, 1, "", « »)`, whatever the arity.
        self.install_fn_name_length(w, "", 1);
        Ok(NanBox::handle(w.to_raw()))
    }

    /// Calls a promising wrapper: the export runs at once, as an activation
    /// that a `Suspending` import may suspend; the returned promise settles
    /// with its result (or exception) once it finishes, however many
    /// suspensions later.
    pub(crate) fn wasm_promising_call(
        &mut self,
        data: Handle,
        args: &[NanBox],
    ) -> Result<NanBox, ExecError> {
        let p = self.fresh_promise();
        let r = self.wasm_marshal(|me| {
            let addr = me
                .wasm_obj_addr(data, WASM_FUNC_ADDR)
                .ok_or_else(|| me.wasm_runtime_error("not a promising function"))?;
            let ty = me
                .wasm
                .store
                .func_type(addr)
                .cloned()
                .ok_or_else(|| me.wasm_runtime_error("no such function"))?;
            if has_v128(&ty) {
                return Err(me.wasm_type_error(V128_JS));
            }
            let mut val_args = Vec::with_capacity(ty.params.len());
            for (i, t) in ty.params.iter().enumerate() {
                let v = args.get(i).copied().unwrap_or(NanBox::undefined());
                val_args.push(me.js_to_wasm(v, *t)?);
            }
            me.wasm.promising_next = true;
            me.wasm_run(|store, host| store.invoke_suspendable(addr, &val_args, host))
        });
        self.wasm_jspi_step(p, r)?;
        Ok(NanBox::handle(p.to_raw()))
    }

    /// Where a promising activation got to: finished (settle its promise
    /// `p` with the result, the exception or the trap), or suspended (wait
    /// for the promise it suspended on, then resume it).
    fn wasm_jspi_step(
        &mut self,
        p: Handle,
        r: Result<Result<crate::wasm_rt::Run, WasmRtError>, ExecError>,
    ) -> Result<(), ExecError> {
        let awaited = self.wasm.suspend_on.take();
        let err = match r {
            Ok(Ok(crate::wasm_rt::Run::Done(vals))) => {
                let v = self.wasm_results_to_js(&vals);
                self.settle(p, v, true);
                return Ok(());
            }
            Ok(Ok(crate::wasm_rt::Run::Suspended(s))) => {
                let Some(awaited) = awaited else {
                    let e = self.wasm_runtime_error("suspended without a promise");
                    return self.wasm_jspi_reject(p, e);
                };
                let id = if let Some(id) = self.wasm.cont_free.pop() {
                    self.wasm.conts[id as usize] = Some(s);
                    id
                } else {
                    self.wasm.conts.push(Some(s));
                    (self.wasm.conts.len() - 1) as u32
                };
                let data = self.realm.new_object();
                self.realm
                    .set_hidden_property(data, WASM_JSPI_CONT, NanBox::number(f64::from(id)));
                self.realm
                    .set_hidden_property(data, WASM_JSPI_PROMISE, NanBox::handle(p.to_raw()));
                let on_f = self.realm.new_bound_native(N_WASM_JSPI_FULFILLED, data);
                let on_r = self.realm.new_bound_native(N_WASM_JSPI_REJECTED, data);
                self.register_then(
                    awaited,
                    NanBox::handle(on_f.to_raw()),
                    NanBox::handle(on_r.to_raw()),
                    false,
                );
                return Ok(());
            }
            Ok(Err(trap)) => self.wasm_trap_to_js(&trap),
            Err(e) => e,
        };
        self.wasm_jspi_reject(p, err)
    }

    /// Rejects promise `p` with a thrown exception (other completions —
    /// termination — propagate).
    fn wasm_jspi_reject(&mut self, p: Handle, e: ExecError) -> Result<(), ExecError> {
        match e {
            ExecError::Throw(v) => {
                self.settle(p, v, false);
                Ok(())
            }
            other => Err(other),
        }
    }

    /// A resume reaction: the promise suspended activation `data` waited on
    /// settled. A value is the `Suspending` import's result (converted to
    /// its result types); a rejection — or a failed conversion — is thrown
    /// at the import call. The activation then continues.
    pub(crate) fn wasm_jspi_resume(
        &mut self,
        id: u16,
        data: Handle,
        args: &[NanBox],
    ) -> Result<NanBox, ExecError> {
        let v = args.first().copied().unwrap_or(NanBox::undefined());
        let Some(cont) = self.wasm_obj_addr(data, WASM_JSPI_CONT) else {
            return Ok(NanBox::undefined());
        };
        let Some(p) = self
            .realm
            .get_property(data, WASM_JSPI_PROMISE)
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw)
        else {
            return Ok(NanBox::undefined());
        };
        let Some(results) = self
            .wasm
            .conts
            .get(cont as usize)
            .and_then(Option::as_deref)
            .map(|s| s.host_results().to_vec())
        else {
            return Ok(NanBox::undefined());
        };
        let r = self.wasm_marshal(|me| {
            // (Converted while the activation still counts as suspended,
            // so no collection frees what its stack holds.)
            let outcome = if id == N_WASM_JSPI_FULFILLED {
                match me.wasm_import_results(v, &results) {
                    Ok(vals) => Ok(vals),
                    Err(ExecError::Throw(e)) => Err(me.wasm_exn_of_js_idle(e)),
                    Err(other) => return Err(other),
                }
            } else {
                Err(me.wasm_exn_of_js_idle(v))
            };
            let Some(s) = me.wasm.conts.get_mut(cont as usize).and_then(Option::take) else {
                return Err(me.wasm_runtime_error("no such suspended activation"));
            };
            me.wasm.cont_free.push(cont);
            me.wasm.promising_next = true;
            me.wasm_run(|store, host| store.resume(s, outcome, host))
        });
        self.wasm_jspi_step(p, r)?;
        Ok(NanBox::undefined())
    }

    /// [`wasm_exn_of_js`](Self::wasm_exn_of_js) while wasm is idle (the
    /// store is the interpreter's).
    fn wasm_exn_of_js_idle(&mut self, v: NanBox) -> u32 {
        let limits = self.realm.limits.wasm;
        let mut store = core::mem::replace(&mut self.wasm.store, Store::new(limits));
        let exn = self.wasm_exn_of_js(&mut store, v);
        self.wasm.store = store;
        exn
    }

    // ----- exceptions -------------------------------------------------------

    /// The JS error a wasm execution ended with: the uncaught wasm exception
    /// (see [`wasm_exn_to_js`](Self::wasm_exn_to_js)), or a
    /// `WebAssembly.RuntimeError` for a trap.
    fn wasm_trap_to_js(&mut self, e: &WasmRtError) -> ExecError {
        if e.0 == crate::wasm_rt::EXCEPTION
            && let Some(exn) = self.wasm.store.take_exception()
        {
            return ExecError::Throw(self.wasm_exn_to_js(exn));
        }
        self.wasm_runtime_error(e.0)
    }

    /// A wasm exception as a JS value: a JS value thrown through wasm
    /// (`WebAssembly.JSTag`) is itself again; any other exception is its
    /// `WebAssembly.Exception` (one object per exception).
    fn wasm_exn_to_js(&mut self, exn: u32) -> NanBox {
        if self.wasm.store.exception_tag(exn) == Some(self.wasm.js_tag)
            && let Some([Val::ExternRef(t)]) = self.wasm.store.exception_args(exn).as_deref()
        {
            return t
                .and_then(|t| self.wasm.externs.get(t as usize).copied())
                .unwrap_or(NanBox::null());
        }
        NanBox::handle(self.wasm_exn_object(exn).to_raw())
    }

    /// A JS value thrown into wasm as a wasm exception: a
    /// `WebAssembly.Exception` is its exception; anything else is wrapped in
    /// a new `WebAssembly.JSTag` exception (allocated in `store`, the store
    /// in use).
    fn wasm_exn_of_js(&mut self, store: &mut Store<Rc<Module>>, v: NanBox) -> u32 {
        if let Some(a) = v
            .as_handle()
            .and_then(|h| self.wasm_obj_addr(Handle::from_raw(h), WASM_EXN_ADDR))
        {
            return a;
        }
        let token = self.wasm_extern_token(v);
        store
            .alloc_exception(self.wasm.js_tag, &[Val::ExternRef(Some(token))])
            .unwrap_or(0)
    }

    /// The `WebAssembly.Exception` for exception `exn` (one per address).
    fn wasm_exn_object(&mut self, exn: u32) -> Handle {
        if let Some(o) = self.wasm.exn_objs.get(&exn) {
            return *o;
        }
        let proto = self.wasm_interface_proto("Exception");
        let o = self.realm.new_object_with_proto(proto);
        self.realm
            .set_hidden_property(o, WASM_EXN_ADDR, NanBox::number(f64::from(exn)));
        self.wasm.exn_objs.insert(exn, o);
        o
    }

    /// The `WebAssembly.Tag` for tag `addr` (one per address).
    fn wasm_tag_object(&mut self, addr: u32) -> Handle {
        if let Some(o) = self.wasm.tag_objs.get(&addr) {
            return *o;
        }
        let proto = self.wasm_interface_proto("Tag");
        let o = self.realm.new_object_with_proto(proto);
        self.realm
            .set_hidden_property(o, WASM_TAG_ADDR, NanBox::number(f64::from(addr)));
        self.wasm.tag_objs.insert(addr, o);
        o
    }

    /// The tag address behind `v` if it is a `WebAssembly.Tag`.
    fn wasm_tag_of(&self, v: NanBox) -> Option<u32> {
        self.wasm_obj_addr(Handle::from_raw(v.as_handle()?), WASM_TAG_ADDR)
    }

    /// `new WebAssembly.Tag({ parameters })`.
    fn wasm_construct_tag(&mut self, desc: NanBox) -> Result<NanBox, ExecError> {
        let Some(dh) = desc
            .as_handle()
            .map(Handle::from_raw)
            .filter(|_| self.is_object_value(desc))
        else {
            return Err(self.wasm_type_error("WebAssembly.Tag: descriptor must be an object"));
        };
        let ps = self.read_member(dh, "parameters")?;
        let list = self.wasm_sequence(ps, "WebAssembly.Tag: parameters")?;
        let mut params = Vec::with_capacity(list.len());
        for v in list {
            let s = self.coerce_to_string(v)?;
            let t = parse_val_type(&s)
                .ok_or_else(|| self.wasm_type_error("WebAssembly.Tag: invalid value type"))?;
            params.push(t);
        }
        let addr = self
            .wasm
            .store
            .alloc_tag(FuncType {
                params,
                results: Vec::new(),
            })
            .map_err(|e| self.wasm_type_error(e.0))?;
        Ok(NanBox::handle(self.wasm_tag_object(addr).to_raw()))
    }

    /// The elements of an iterable (a WebIDL `sequence<T>`): `GetMethod(v,
    /// @@iterator)`, call it, read `next` once, then step until `done`.
    fn wasm_sequence(&mut self, v: NanBox, what: &str) -> Result<Vec<NanBox>, ExecError> {
        let not_seq =
            |me: &mut Self| me.wasm_type_error(&alloc::format!("{what} must be a sequence"));
        let Some(h) = v
            .as_handle()
            .map(Handle::from_raw)
            .filter(|_| self.is_object_value(v))
        else {
            return Err(not_seq(self));
        };
        let sym = self.well_known_symbol("iterator");
        let key = self.member_key(sym);
        let method = self.read_member(h, &key)?;
        if !self.is_callable_value(method) {
            return Err(not_seq(self));
        }
        let iter = self.call_with_this(method, v, &[])?;
        let Some(ih) = iter
            .as_handle()
            .map(Handle::from_raw)
            .filter(|_| self.is_object_value(iter))
        else {
            return Err(self.wasm_type_error("iterator is not an object"));
        };
        let next = self.read_member(ih, "next")?;
        let mut out = Vec::new();
        loop {
            let r = self.call_with_this(next, iter, &[])?;
            let Some(rh) = r
                .as_handle()
                .map(Handle::from_raw)
                .filter(|_| self.is_object_value(r))
            else {
                return Err(self.wasm_type_error("iterator result is not an object"));
            };
            let done = self.read_member(rh, "done")?;
            if self.realm.truthy(done) {
                return Ok(out);
            }
            out.push(self.read_member(rh, "value")?);
        }
    }

    /// `new WebAssembly.Exception(tag, payload, options?)`.
    fn wasm_construct_exception(&mut self, args: &[NanBox]) -> Result<NanBox, ExecError> {
        self.wasm_marshal(|me| me.wasm_construct_exception_inner(args))
    }

    fn wasm_construct_exception_inner(&mut self, args: &[NanBox]) -> Result<NanBox, ExecError> {
        let arg = |i: usize| args.get(i).copied().unwrap_or(NanBox::undefined());
        let tag = self.wasm_tag_of(arg(0)).ok_or_else(|| {
            self.wasm_type_error("WebAssembly.Exception: tag must be a WebAssembly.Tag")
        })?;
        if tag == self.wasm.js_tag {
            return Err(self.wasm_type_error("WebAssembly.Exception: cannot use WebAssembly.JSTag"));
        }
        let params = self
            .wasm
            .store
            .tag_type(tag)
            .map(|t| t.params.clone())
            .unwrap_or_default();
        let payload = self.wasm_sequence(arg(1), "WebAssembly.Exception: payload")?;
        if payload.len() != params.len() {
            return Err(self.wasm_type_error("WebAssembly.Exception: wrong payload length"));
        }
        let mut vals = Vec::with_capacity(params.len());
        for (v, t) in payload.iter().zip(&params) {
            vals.push(self.js_to_wasm(*v, *t)?);
        }
        let trace = match arg(2).as_handle().map(Handle::from_raw) {
            Some(h) if self.is_object_value(arg(2)) => {
                let ts = self.read_member(h, "traceStack")?;
                self.realm.truthy(ts)
            }
            _ => false,
        };
        let exn = self
            .wasm
            .store
            .alloc_exception(tag, &vals)
            .map_err(|e| self.wasm_type_error(e.0))?;
        let o = self.wasm_exn_object(exn);
        if trace {
            // `traceStack`: the engine's own stack trace at construction (the
            // one an `Error` made here would carry), headed by the
            // exception's name. A writable, configurable own data property.
            let e = self.make_error(N_ERROR_BASE, None);
            let st = match e.as_handle().map(Handle::from_raw) {
                Some(eh) => self.read_member(eh, "stack")?,
                None => NanBox::undefined(),
            };
            let text = if st.is_undefined() {
                String::new()
            } else {
                self.coerce_to_string(st)?
            };
            let frames = text.split_once('\n').map_or("", |(_, rest)| rest);
            let full = if frames.is_empty() {
                String::from("WebAssembly.Exception")
            } else {
                alloc::format!("WebAssembly.Exception\n{frames}")
            };
            let sv = self.new_str(&full);
            self.realm.set_property(o, "stack", sv);
            self.realm.mark_hidden(o, "stack");
        }
        Ok(NanBox::handle(o.to_raw()))
    }

    /// `Exception.prototype.getArg(tag, index)` / `is(tag)` on exception
    /// `exn`.
    fn wasm_exn_method(&mut self, id: u16, exn: u32, args: &[NanBox]) -> Result<NanBox, ExecError> {
        let arg = |i: usize| args.get(i).copied().unwrap_or(NanBox::undefined());
        let tag = self.wasm_tag_of(arg(0)).ok_or_else(|| {
            self.wasm_type_error("WebAssembly.Exception: tag must be a WebAssembly.Tag")
        })?;
        let same = self.wasm.store.exception_tag(exn) == Some(tag);
        if id == N_WASM_EXN_IS {
            return Ok(NanBox::boolean(same));
        }
        if !same {
            return Err(self.wasm_type_error("WebAssembly.Exception.getArg: tag mismatch"));
        }
        if args.len() < 2 {
            return Err(self.wasm_type_error("WebAssembly.Exception.getArg: missing index"));
        }
        let i = self.wasm_index_or_range_error(arg(1))? as usize;
        let vals = self.wasm.store.exception_args(exn).unwrap_or_default();
        let Some(v) = vals.get(i).copied() else {
            return Err(self.wasm_range_error("WebAssembly.Exception.getArg: index out of range"));
        };
        if js_opaque(v.val_type()) {
            return Err(self.wasm_type_error(V128_JS));
        }
        Ok(self.wasm_to_js(v))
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
                self.wasm_mem_install_bytes(mo, bytes);
            }
        }
    }

    /// The current `buffer` of memory object `mo`.
    fn wasm_mem_buffer(&self, mo: Handle) -> Option<Handle> {
        self.realm
            .get_property(mo, WASM_MEM_BUFFER)
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw)
    }

    /// Whether `buf` is resizable (an `ArrayBuffer`) or growable (a
    /// `SharedArrayBuffer`).
    fn wasm_buffer_resizable(&self, buf: Handle) -> bool {
        self.realm.get_property(buf, ARRAY_BUFFER_MAXLEN).is_some()
    }

    /// Memory `mo`'s bytes after a size change (the JS API's "refresh the
    /// memory buffer"): a resizable `buffer` stays and takes the new length;
    /// a fixed-length one is detached and replaced.
    fn wasm_mem_install_bytes(&mut self, mo: Handle, mut bytes: Vec<u8>) {
        if let Some(buf) = self.wasm_mem_buffer(mo)
            && self.wasm_buffer_resizable(buf)
            && let Some(bh) = self.array_buffer_bytes(buf)
        {
            let len = bytes.len();
            let pages = len / WASM_PAGE;
            self.realm.swap_owned_bytes(bh, &mut bytes);
            // (Length-tracking views re-span the new length.)
            self.realm.resize_buffer(bh, len);
            self.realm
                .set_hidden_property(mo, WASM_MEM_PAGES, NanBox::number(pages as f64));
            return;
        }
        self.wasm_mem_replace_buffer(mo, bytes);
    }

    /// The `maxByteLength` of memory `mo`'s resizable buffer: its maximum
    /// (65,536 pages when it declares none), in bytes.
    fn wasm_mem_max_bytes(&self, mo: Handle) -> f64 {
        let max = self
            .realm
            .get_property(mo, WASM_MEM_MAX)
            .and_then(|v| v.as_number())
            .unwrap_or(65536.0)
            .min(65536.0);
        max * WASM_PAGE as f64
    }

    /// `Memory.prototype.toFixedLengthBuffer()` / `toResizableBuffer()`: the
    /// current `buffer` when it already has that kind, else a new one of it
    /// over the same bytes, which becomes `buffer` — an unshared memory's
    /// old buffer is detached; a shared memory's is left as it is.
    fn wasm_mem_to_buffer(&mut self, mo: Handle, resizable: bool) -> NanBox {
        let shared = self
            .wasm_obj_addr(mo, WASM_MEM_ADDR)
            .and_then(|a| Some((a, self.wasm.store.memory_shared_block(a)?)));
        if let Some((addr, _)) = &shared {
            self.wasm_shared_buffer_refresh(mo, *addr);
        }
        let cur = self.wasm_mem_buffer(mo);
        if let Some(buf) = cur
            && self.wasm_buffer_resizable(buf) == resizable
        {
            return NanBox::handle(buf.to_raw());
        }
        let buf = if let Some((_, block)) = shared {
            if resizable {
                let buf = self.make_array_buffer_over_shared(block);
                let max = self.wasm_mem_max_bytes(mo);
                self.realm
                    .set_hidden_property(buf, ARRAY_BUFFER_MAXLEN, NanBox::number(max));
                self.realm.set_hidden_property(
                    buf,
                    WASM_BUFFER_MEMORY,
                    NanBox::handle(mo.to_raw()),
                );
                self.realm.freeze_object(buf);
                buf
            } else {
                self.wasm_shared_buffer(block, Some(mo))
            }
        } else {
            let mut bytes = Vec::new();
            if let Some(bh) = self.wasm_mem_store(mo) {
                self.realm.swap_owned_bytes(bh, &mut bytes);
            }
            if let Some(old) = cur {
                self.detach_array_buffer(old);
            }
            let buf = self.wasm_array_buffer_owning(bytes);
            if resizable {
                let max = self.wasm_mem_max_bytes(mo);
                self.realm
                    .set_hidden_property(buf, ARRAY_BUFFER_MAXLEN, NanBox::number(max));
            }
            self.realm
                .set_hidden_property(buf, WASM_BUFFER_MEMORY, NanBox::handle(mo.to_raw()));
            buf
        };
        let v = NanBox::handle(buf.to_raw());
        self.realm.set_hidden_property(mo, WASM_MEM_BUFFER, v);
        v
    }

    /// The JS API's `HostResizeArrayBuffer` / `HostGrowSharedArrayBuffer`
    /// for a `WebAssembly.Memory`'s resizable buffer (`None` for any other
    /// buffer, which the ArrayBuffer builtins resize themselves): the new
    /// length must be a whole number of pages, no shorter than the current
    /// one, and the memory grows by the difference (`RangeError` when any of
    /// that fails); the buffer then shows the grown memory.
    pub(crate) fn wasm_buffer_resize_hook(
        &mut self,
        buf: Handle,
        new_len: usize,
    ) -> Option<Result<(), ExecError>> {
        let mo = self
            .realm
            .get_property(buf, WASM_BUFFER_MEMORY)?
            .as_handle()
            .map(Handle::from_raw)?;
        let cur = self
            .array_buffer_bytes(buf)
            .and_then(|bh| self.realm.bytes_len(bh))
            .unwrap_or(0);
        if !new_len.is_multiple_of(WASM_PAGE) {
            return Some(Err(self.wasm_range_error(
                "a WebAssembly.Memory's buffer can only change by whole pages",
            )));
        }
        if new_len < cur {
            return Some(Err(
                self.wasm_range_error("a WebAssembly.Memory's buffer cannot shrink")
            ));
        }
        let delta = ((new_len - cur) / WASM_PAGE) as u64;
        Some(self.wasm_mem_grow_by(mo, delta).map(|_| ()))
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
            .set_hidden_property(buf, WASM_BUFFER_MEMORY, NanBox::handle(mem_obj.to_raw()));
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

    /// Builds a `WebAssembly.Memory` object over `buf` (an ArrayBuffer), with
    /// the page count and (optional) maximum recorded; `buffer` and `grow`
    /// come from `WebAssembly.Memory.prototype`.
    fn make_wasm_memory_object(
        &mut self,
        buf: Handle,
        pages: usize,
        maximum: Option<usize>,
    ) -> Handle {
        let proto = self.wasm_interface_proto("Memory");
        let mem = self.realm.new_object_with_proto(proto);
        self.realm
            .set_hidden_property(buf, WASM_BUFFER_MEMORY, NanBox::handle(mem.to_raw()));
        self.realm
            .set_hidden_property(mem, WASM_MEM_BUFFER, NanBox::handle(buf.to_raw()));
        self.realm
            .set_hidden_property(mem, WASM_MEM_PAGES, NanBox::number(pages as f64));
        self.realm.set_hidden_property(
            mem,
            WASM_MEM_MAX,
            maximum.map_or(NanBox::undefined(), |m| NanBox::number(m as f64)),
        );
        mem
    }

    /// `new WebAssembly.Memory({ address?, initial, maximum?, shared? })`: a
    /// fresh store memory whose bytes its `ArrayBuffer` owns while wasm is
    /// idle. The sizes are address values — WebIDL `[EnforceRange] unsigned
    /// long`s, or `BigInt`s for `address: "i64"` (memory64) — a `TypeError`
    /// out of range; sizes beyond the memory type's bound (65,536 pages,
    /// 2^48 for memory64), the configured cap or `maximum` are a
    /// `RangeError`.
    fn wasm_construct_memory(&mut self, desc: NanBox) -> Result<NanBox, ExecError> {
        const WHAT: &str = "WebAssembly.Memory";
        let dh = self.wasm_descriptor(desc, WHAT)?;
        // Dictionary members in lexicographic order.
        let addr64 = self.wasm_address_member(dh, WHAT)?;
        let initial = self.wasm_addr_member(dh, "initial", addr64)?;
        let maximum = self.wasm_addr_member(dh, "maximum", addr64)?;
        let minimum = self.wasm_addr_member(dh, "minimum", addr64)?;
        let sv = self.read_member(dh, "shared")?;
        let shared = self.realm.truthy(sv);
        let initial = self.wasm_initial_or_minimum(initial, minimum, WHAT)?;
        let type_cap: u64 = if addr64 { 1 << 48 } else { 65536 };
        if initial > type_cap || maximum.is_some_and(|m| m > type_cap) {
            return Err(self.wasm_range_error("WebAssembly.Memory: size exceeds the maximum"));
        }
        if maximum.is_some_and(|m| m < initial) {
            return Err(self.wasm_range_error("WebAssembly.Memory: initial exceeds maximum"));
        }
        if initial > u64::from(self.realm.limits.wasm.max_mem_pages.min(65536)) {
            return Err(self.wasm_range_error("WebAssembly.Memory: size exceeds the memory limit"));
        }
        if shared {
            if maximum.is_none() {
                return Err(
                    self.wasm_type_error("WebAssembly.Memory: a shared memory needs a maximum")
                );
            }
            self.wasm_sync_limits();
            let ty = crate::wasm_rt::MemType {
                min: initial,
                max: maximum,
                shared: true,
                addr64,
            };
            let addr = self
                .wasm
                .store
                .alloc_memory(ty)
                .map_err(|_| self.wasm_range_error("WebAssembly.Memory: out of memory"))?;
            let grown = self.wasm.store.take_memory_allocated();
            self.realm.adjust_external_memory(grown as isize);
            let mo = self.wasm_memory_object(addr);
            return Ok(NanBox::handle(mo.to_raw()));
        }
        let mut bytes = Vec::new();
        let len = initial as usize * WASM_PAGE;
        if bytes.try_reserve_exact(len).is_err() {
            return Err(self.wasm_range_error("WebAssembly.Memory: out of memory"));
        }
        bytes.resize(len, 0);
        self.realm.adjust_external_memory(len as isize);
        let buf = self.wasm_array_buffer_owning(bytes);
        let mo = self.make_wasm_memory_object(buf, initial as usize, maximum.map(|m| m as usize));
        let addr = self
            .wasm
            .store
            .alloc_memory_from(Vec::new(), maximum, addr64);
        self.wasm_register_memory(mo, addr);
        Ok(NanBox::handle(mo.to_raw()))
    }

    /// Whether memory object `mo` is a memory64.
    fn wasm_mem_addr64(&self, mo: Handle) -> bool {
        self.wasm_obj_addr(mo, WASM_MEM_ADDR)
            .is_some_and(|a| self.wasm.store.memory_addr64(a))
    }

    /// `Memory.prototype.grow(delta)` → the old page count. The current
    /// `ArrayBuffer` is detached (its views go to length 0) and a fresh one
    /// over the grown bytes becomes `Memory.buffer` — even for a zero delta,
    /// as the JS API requires; the bytes move without a copy.
    fn wasm_mem_grow(&mut self, mo: Handle, delta: NanBox) -> Result<NanBox, ExecError> {
        let addr64 = self.wasm_mem_addr64(mo);
        let delta = self.wasm_addr_value(delta, addr64, "delta")?;
        self.wasm_mem_grow_by(mo, delta)
    }

    /// Grows memory `mo` by `delta` pages (the shared work of
    /// `Memory.prototype.grow` and a resizable buffer's `resize`/`grow`);
    /// the old size as an address value.
    fn wasm_mem_grow_by(&mut self, mo: Handle, delta: u64) -> Result<NanBox, ExecError> {
        let addr64 = self.wasm_mem_addr64(mo);
        // A shared memory grows in place in its Shared Data Block (every
        // agent's view sees it); `buffer` becomes a new, longer
        // `SharedArrayBuffer`, and the old one is not detached.
        if let Some(addr) = self.wasm_obj_addr(mo, WASM_MEM_ADDR)
            && self.wasm.store.memory_shared_block(addr).is_some()
        {
            self.wasm_sync_limits();
            let old = self.wasm.store.grow_memory(addr, delta).ok_or_else(|| {
                self.wasm_range_error("WebAssembly.Memory.grow: exceeds the maximum")
            })?;
            let grown = self.wasm.store.take_memory_allocated();
            self.realm.adjust_external_memory(grown as isize);
            self.realm
                .set_hidden_property(mo, WASM_MEM_PAGES, NanBox::number(-1.0));
            self.wasm_shared_buffer_refresh(mo, addr);
            return Ok(self.wasm_addr_to_js(old, addr64));
        }
        let old_pages = self
            .realm
            .get_property(mo, WASM_MEM_PAGES)
            .and_then(|v| v.as_number())
            .unwrap_or(0.0) as u64;
        let max = self
            .realm
            .get_property(mo, WASM_MEM_MAX)
            .and_then(|v| v.as_number())
            .map_or(65536, |m| (m as u64).min(65536));
        let new_pages = old_pages.saturating_add(delta);
        if new_pages > max || new_pages > u64::from(self.realm.limits.wasm.max_mem_pages) {
            return Err(self.wasm_range_error("WebAssembly.Memory.grow: exceeds the maximum"));
        }
        let mut bytes = Vec::new();
        let bytes_h = self.wasm_mem_store(mo);
        if let Some(bh) = bytes_h {
            self.realm.swap_owned_bytes(bh, &mut bytes);
        }
        let new_len = new_pages as usize * WASM_PAGE;
        if bytes
            .try_reserve_exact(new_len.saturating_sub(bytes.len()))
            .is_err()
        {
            if let Some(bh) = bytes_h {
                self.realm.swap_owned_bytes(bh, &mut bytes);
            }
            return Err(self.wasm_range_error("WebAssembly.Memory.grow: out of memory"));
        }
        self.realm
            .adjust_external_memory(new_len.saturating_sub(bytes.len()) as isize);
        bytes.resize(new_len, 0);
        self.wasm_mem_install_bytes(mo, bytes);
        Ok(self.wasm_addr_to_js(old_pages, addr64))
    }

    fn wasm_register_memory(&mut self, mo: Handle, addr: u32) {
        self.realm
            .set_hidden_property(mo, WASM_MEM_ADDR, NanBox::number(f64::from(addr)));
        self.wasm.mem_objs.insert(addr, mo);
        // The bytes live in the `ArrayBuffer`; wasm faults them in. (A
        // shared memory's live in its Shared Data Block, for both.)
        if self.wasm.store.memory_shared_block(addr).is_none() {
            self.wasm.store.set_memory_external(addr, true);
        }
    }

    /// A frozen `SharedArrayBuffer` over shared memory `addr`'s Shared Data
    /// Block, at its current length (the JS API's buffer of a shared memory).
    fn wasm_shared_buffer(
        &mut self,
        block: alloc::sync::Arc<crate::cell::SharedBlock>,
        mo: Option<Handle>,
    ) -> Handle {
        let len = block.len();
        let buf = self.make_array_buffer_over_shared(block.clone());
        // Fixed at the current length: growing the memory later makes a new
        // buffer and leaves this one as it is.
        let bytes = self.realm.new_bytes_over_shared_fixed(block, len);
        self.realm
            .set_hidden_property(buf, ARRAY_BUFFER_BYTES, NanBox::handle(bytes.to_raw()));
        if let Some(mo) = mo {
            self.realm
                .set_hidden_property(buf, WASM_BUFFER_MEMORY, NanBox::handle(mo.to_raw()));
        }
        self.realm.freeze_object(buf);
        buf
    }

    /// Installs a fresh `SharedArrayBuffer` as shared memory `mo`'s `buffer`
    /// when the memory's size changed since the current one was made (wasm
    /// or `grow` grew it): a shared memory's old buffer is never detached,
    /// it just keeps its length. Returns the current buffer.
    fn wasm_shared_buffer_refresh(&mut self, mo: Handle, addr: u32) -> NanBox {
        let cur = self.realm.get_property(mo, WASM_MEM_BUFFER);
        let pages = self
            .realm
            .get_property(mo, WASM_MEM_PAGES)
            .and_then(|v| v.as_number())
            .unwrap_or(0.0) as usize;
        let len = self.wasm.store.memory_len(addr).unwrap_or(0);
        if let Some(cur) = cur {
            // A growable buffer always shows the memory's current length
            // (its length-tracking views re-span it).
            if let Some(b) = cur
                .as_handle()
                .map(Handle::from_raw)
                .filter(|b| self.wasm_buffer_resizable(*b))
            {
                if len != pages * WASM_PAGE {
                    if let Some(bh) = self.array_buffer_bytes(b) {
                        self.realm.resize_buffer(bh, len);
                    }
                    self.realm.set_hidden_property(
                        mo,
                        WASM_MEM_PAGES,
                        NanBox::number((len / WASM_PAGE) as f64),
                    );
                }
                return cur;
            }
            if len == pages * WASM_PAGE {
                return cur;
            }
        }
        let Some(block) = self.wasm.store.memory_shared_block(addr) else {
            return cur.unwrap_or(NanBox::undefined());
        };
        let buf = NanBox::handle(self.wasm_shared_buffer(block, Some(mo)).to_raw());
        self.realm.set_hidden_property(mo, WASM_MEM_BUFFER, buf);
        self.realm.set_hidden_property(
            mo,
            WASM_MEM_PAGES,
            NanBox::number((len / WASM_PAGE) as f64),
        );
        buf
    }

    /// The Shared Data Block and maximum page count of `h` when it is a
    /// shared `WebAssembly.Memory` — what crosses to another agent (a
    /// `$262.agent` broadcast, a structured clone) to rebuild it there.
    pub(crate) fn wasm_shared_memory_parts(
        &self,
        h: Handle,
    ) -> Option<(alloc::sync::Arc<crate::cell::SharedBlock>, u32)> {
        let addr = self.realm.get_property(h, WASM_MEM_ADDR)?.as_number()? as u32;
        if self.wasm.mem_objs.get(&addr) != Some(&h) {
            return None;
        }
        let block = self.wasm.store.memory_shared_block(addr)?;
        // A shared memory always declares a maximum.
        let max = self.wasm.store.memory_max(addr)?;
        Some((block, u32::try_from(max).unwrap_or(u32::MAX)))
    }

    /// A `WebAssembly.Memory` over an existing shared memory's Shared Data
    /// Block (adopted from another agent, or a structured clone): wasm and
    /// JS here and there see the same bytes, and growth anywhere is seen
    /// everywhere.
    pub(crate) fn wasm_memory_over_shared(
        &mut self,
        block: alloc::sync::Arc<crate::cell::SharedBlock>,
        max: u32,
    ) -> Handle {
        let addr = self
            .wasm
            .store
            .alloc_shared_memory(block, Some(u64::from(max)), false);
        self.wasm_memory_object(addr)
    }

    /// The `WebAssembly.Memory` for memory `addr` (created on first export:
    /// the bytes move from the store into its `ArrayBuffer`; a shared
    /// memory's stay in its Shared Data Block, which a `SharedArrayBuffer`
    /// views).
    fn wasm_memory_object(&mut self, addr: u32) -> Handle {
        if let Some(mo) = self.wasm.mem_objs.get(&addr) {
            return *mo;
        }
        let max = self.wasm.store.memory_max(addr).map(|m| m as usize);
        if let Some(block) = self.wasm.store.memory_shared_block(addr) {
            let pages = block.len() / WASM_PAGE;
            let buf = self.wasm_shared_buffer(block, None);
            let mo = self.make_wasm_memory_object(buf, pages, max);
            self.wasm_register_memory(mo, addr);
            return mo;
        }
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
        let proto = self.wasm_interface_proto("Global");
        let g = self.realm.new_object_with_proto(proto);
        self.realm
            .set_hidden_property(g, WASM_GLOBAL_ADDR, NanBox::number(f64::from(addr)));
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
        if js_opaque(v.val_type()) {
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
        let desc = args.first().copied().unwrap_or(NanBox::undefined());
        let dh = self.wasm_descriptor(desc, "WebAssembly.Global")?;
        // Dictionary members in lexicographic order: `mutable`, `value`.
        let mv = self.read_member(dh, "mutable")?;
        let mutable = self.realm.truthy(mv);
        let tv = self.read_member(dh, "value")?;
        let ts = self.coerce_to_string(tv)?;
        let ty = parse_val_type(&ts)
            .ok_or_else(|| self.wasm_type_error("WebAssembly.Global: invalid value type"))?;
        if js_opaque(ty) {
            return Err(self.wasm_type_error(V128_JS));
        }
        let val = self.wasm_arg_or_default(args, 1, ty)?;
        self.wasm_sync_limits();
        let addr = self
            .wasm
            .store
            .alloc_global(GlobalType { ty, mutable }, val)
            .map_err(|e| self.wasm_type_error(e.0))?;
        Ok(NanBox::handle(self.wasm_global_object(addr).to_raw()))
    }

    /// A WebIDL dictionary argument: an object (`null`/`undefined` are not
    /// accepted where the dictionary has required members).
    fn wasm_descriptor(&mut self, desc: NanBox, what: &str) -> Result<Handle, ExecError> {
        desc.as_handle()
            .map(Handle::from_raw)
            .filter(|_| self.is_object_value(desc))
            .ok_or_else(|| {
                self.wasm_type_error(&alloc::format!("{what}: descriptor must be an object"))
            })
    }

    /// The `address` member of a memory/table descriptor (memory64's
    /// `AddressType`, `index` in earlier drafts): `"i32"` or absent. A
    /// 64-bit address space is not supported (`TypeError`).
    /// A descriptor's `address` member (memory64): `true` for `"i64"`,
    /// `false` for `"i32"` or none; anything else is a `TypeError`.
    fn wasm_address_member(&mut self, dh: Handle, what: &str) -> Result<bool, ExecError> {
        let v = self.read_member(dh, "address")?;
        if v.is_undefined() {
            return Ok(false);
        }
        let s = self.coerce_to_string(v)?;
        match s.as_str() {
            "i32" => Ok(false),
            "i64" => Ok(true),
            _ => {
                Err(self
                    .wasm_type_error(&alloc::format!("{what}: unsupported address type \"{s}\"")))
            }
        }
    }

    /// `AddressValueToU64`: an `i32` address value is an `[EnforceRange]
    /// unsigned long`; an `i64` one (memory64) a `BigInt` in `0..2^64`
    /// (`ToBigInt`, so a Number is a `TypeError`).
    fn wasm_addr_value(&mut self, v: NanBox, addr64: bool, what: &str) -> Result<u64, ExecError> {
        if !addr64 {
            return self.wasm_index_arg(v, what).map(u64::from);
        }
        let big = self.coerce_to_bigint(v)?;
        let n = big.to_u64_wrapping();
        let back = crate::bignum::BigInt::from_i128(i128::from(n));
        if back != big {
            return Err(self.wasm_type_error(&alloc::format!("WebAssembly: invalid {what}")));
        }
        Ok(n)
    }

    /// `U64ToAddressValue`: a Number for `i32`, a `BigInt` for `i64`.
    fn wasm_addr_to_js(&mut self, v: u64, addr64: bool) -> NanBox {
        if addr64 {
            let big = crate::bignum::BigInt::from_i128(i128::from(v));
            NanBox::handle(self.realm.new_bigint(big).to_raw())
        } else {
            NanBox::number(v as f64)
        }
    }

    /// An optional address-value dictionary member.
    fn wasm_addr_member(
        &mut self,
        dh: Handle,
        name: &str,
        addr64: bool,
    ) -> Result<Option<u64>, ExecError> {
        let v = self.read_member(dh, name)?;
        if v.is_undefined() {
            return Ok(None);
        }
        Ok(Some(self.wasm_addr_value(v, addr64, name)?))
    }

    /// The `initial` and `minimum` members (read by the caller in order):
    /// exactly one of them must be present.
    fn wasm_initial_or_minimum(
        &mut self,
        initial: Option<u64>,
        minimum: Option<u64>,
        what: &str,
    ) -> Result<u64, ExecError> {
        match (initial, minimum) {
            (Some(n), None) | (None, Some(n)) => Ok(n),
            (Some(_), Some(_)) => {
                Err(self.wasm_type_error(&alloc::format!("{what}: both initial and minimum given")))
            }
            (None, None) => {
                Err(self.wasm_type_error(&alloc::format!("{what}: missing initial size")))
            }
        }
    }

    // ----- tables -----------------------------------------------------------

    /// The `WebAssembly.Table` for table `addr` (one object per address, live).
    fn wasm_table_object(&mut self, addr: u32) -> Handle {
        if let Some(t) = self.wasm.table_objs.get(&addr) {
            return *t;
        }
        let proto = self.wasm_interface_proto("Table");
        let table = self.realm.new_object_with_proto(proto);
        self.realm
            .set_hidden_property(table, WASM_TABLE_ADDR, NanBox::number(f64::from(addr)));
        self.wasm.table_objs.insert(addr, table);
        table
    }

    /// WebIDL `[EnforceRange] unsigned long`: `ToNumber`, then a `TypeError`
    /// for NaN, an infinity or anything outside `0..2^32` after truncation.
    fn wasm_index_arg(&mut self, v: NanBox, what: &str) -> Result<u32, ExecError> {
        let n = self.coerce_to_number(v)?;
        let n = self.realm.to_number(n);
        let t = if n.is_finite() {
            crate::common::FloatExt::trunc(n)
        } else {
            n
        };
        if !(0.0..=f64::from(u32::MAX)).contains(&t) {
            return Err(self.wasm_type_error(&alloc::format!("WebAssembly: invalid {what}")));
        }
        Ok(t as u32)
    }

    /// An index argument whose every out-of-range value (NaN, infinities,
    /// negative, ≥ 2^32) is a `RangeError` — `Exception.getArg`'s index.
    fn wasm_index_or_range_error(&mut self, v: NanBox) -> Result<u32, ExecError> {
        let n = self.coerce_to_number(v)?;
        let n = self.realm.to_number(n);
        let t = if n.is_finite() {
            crate::common::FloatExt::trunc(n)
        } else {
            n
        };
        if !(0.0..=f64::from(u32::MAX)).contains(&t) {
            return Err(self.wasm_range_error("WebAssembly: index out of range"));
        }
        Ok(t as u32)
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
        let Some((addr, tt)) = self
            .wasm_obj_addr(table, WASM_TABLE_ADDR)
            .and_then(|a| Some((a, self.wasm.store.table_info(a)?)))
        else {
            return Err(self.wasm_type_error("not a WebAssembly.Table"));
        };
        let (elem, len, addr64) = (tt.elem, tt.min, tt.addr64);
        let arg0 = args.first().copied().unwrap_or(NanBox::undefined());
        match id {
            N_WASM_TABLE_LEN => Ok(self.wasm_addr_to_js(len, addr64)),
            N_WASM_TABLE_GET => {
                let i = self.wasm_addr_value(arg0, addr64, "index")?;
                match self.wasm.store.table_get(addr, i) {
                    Some(v) if js_opaque(v.val_type()) => Err(self.wasm_type_error(V128_JS)),
                    Some(v) => Ok(self.wasm_to_js(v)),
                    None => {
                        Err(self.wasm_range_error("WebAssembly.Table.get: index out of bounds"))
                    }
                }
            }
            N_WASM_TABLE_SET => {
                let i = self.wasm_addr_value(arg0, addr64, "index")?;
                if i >= len {
                    return Err(self.wasm_range_error("WebAssembly.Table.set: index out of bounds"));
                }
                let v = self.wasm_arg_or_default_present(args, 1, elem)?;
                self.wasm
                    .store
                    .table_set(addr, i, v)
                    .map_err(|e| self.wasm_range_error(e.0))?;
                Ok(NanBox::undefined())
            }
            _ => {
                let delta = self.wasm_addr_value(arg0, addr64, "delta")?;
                let init = self.wasm_arg_or_default_present(args, 1, elem)?;
                self.wasm_sync_limits();
                match self.wasm.store.grow_table(addr, delta, init) {
                    Some(old) => Ok(self.wasm_addr_to_js(old, addr64)),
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
        const WHAT: &str = "WebAssembly.Table";
        let desc = args.first().copied().unwrap_or(NanBox::undefined());
        let dh = self.wasm_descriptor(desc, WHAT)?;
        // Dictionary members in lexicographic order.
        let addr64 = self.wasm_address_member(dh, WHAT)?;
        let ev = self.read_member(dh, "element")?;
        if ev.is_undefined() {
            return Err(self.wasm_type_error("WebAssembly.Table: missing element type"));
        }
        let es = self.coerce_to_string(ev)?;
        let elem = parse_val_type(&es)
            .filter(|t| t.is_ref())
            .ok_or_else(|| self.wasm_type_error("WebAssembly.Table: invalid element type"))?;
        let initial = self.wasm_addr_member(dh, "initial", addr64)?;
        let maximum = self.wasm_addr_member(dh, "maximum", addr64)?;
        let minimum = self.wasm_addr_member(dh, "minimum", addr64)?;
        let initial = self.wasm_initial_or_minimum(initial, minimum, WHAT)?;
        if maximum.is_some_and(|m| m < initial) {
            return Err(self.wasm_range_error("WebAssembly.Table: initial exceeds maximum"));
        }
        let init = self.wasm_arg_or_default_present(args, 1, elem)?;
        self.wasm_sync_limits();
        let tt = TableType {
            elem,
            min: initial,
            max: maximum,
            addr64,
        };
        let addr = self
            .wasm
            .store
            .alloc_table(&tt, init)
            .map_err(|e| self.wasm_range_error(e.0))?;
        Ok(NanBox::handle(self.wasm_table_object(addr).to_raw()))
    }

    // ----- modules and instances --------------------------------------------

    /// `importObject[module][field]` through `[[Get]]` (getters and proxies
    /// run, in import order); `importObject[module]` must be an object.
    fn wasm_import_value(
        &mut self,
        imports_obj: NanBox,
        m: &str,
        f: &str,
    ) -> Result<NanBox, ExecError> {
        let not_object = |me: &mut Self| {
            me.wasm_type_error(&alloc::format!("import module \"{m}\" is not an object"))
        };
        let Some(ih) = imports_obj.as_handle().map(Handle::from_raw) else {
            return Err(not_object(self));
        };
        let ns = self.read_member(ih, m)?;
        let Some(nh) = ns
            .as_handle()
            .map(Handle::from_raw)
            .filter(|_| self.is_object_value(ns))
        else {
            return Err(not_object(self));
        };
        self.read_member(nh, f)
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
                } else if vh.is_some_and(|h| self.is_callable(h))
                    || self.wasm_suspending_fn(v).is_some()
                {
                    let id = if let Some(id) = self.wasm.host_free.pop() {
                        self.wasm.host_fns[id as usize] = (v, FuncType::default());
                        id
                    } else {
                        self.wasm.host_fns.push((v, FuncType::default()));
                        (self.wasm.host_fns.len() - 1) as u32
                    };
                    let a = self.wasm.store.alloc_host_func_for(module, *t, id);
                    // (Its type in the store's terms: concrete references
                    // by canonical id.)
                    let ty = self.wasm.store.func_type(a).cloned().unwrap_or_default();
                    self.wasm.host_fns[id as usize].1 = ty;
                    Extern::Func(a)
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
                        ValType::V128 => false,
                        ValType::Ref(rt) => rt.heap.family() != Family::Exn,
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
            ImportDesc::Tag(_) => {
                let a = vh
                    .and_then(|h| self.wasm_obj_addr(h, WASM_TAG_ADDR))
                    .ok_or_else(|| self.wasm_link_error(&what("a WebAssembly.Tag")))?;
                Extern::Tag(a)
            }
        })
    }

    /// Decodes and validates `source` (a `BufferSource`) into a module, or
    /// throws (`TypeError` for a non-buffer, `CompileError` for bad bytes).
    fn wasm_compile(&mut self, source: NanBox) -> Result<Rc<Module>, ExecError> {
        let bytes = self
            .wasm_bytes(source)
            .ok_or_else(|| self.wasm_type_error("WebAssembly: argument must be a BufferSource"))?;
        let m = Module::decode_with_limits(&bytes, &self.realm.limits.wasm)
            .map_err(|e| self.wasm_compile_error(e.0))?;
        Ok(Rc::new(m))
    }

    /// Decodes/validates `source` and builds a `WebAssembly.Module` object
    /// holding the result, or throws.
    pub(crate) fn make_wasm_module(
        &mut self,
        source: NanBox,
        opts: &WasmCompileOpts,
    ) -> Result<NanBox, ExecError> {
        let m = self.wasm_compile_with(source, opts)?;
        let proto = self.wasm_interface_proto("Module");
        Ok(NanBox::handle(
            self.wasm_module_object(m, opts, proto).to_raw(),
        ))
    }

    /// A `WebAssembly.Module` object over a decoded, validated module. The
    /// module is kept with the object (its `[[Module]]`), so instantiating it
    /// never decodes or validates again.
    fn wasm_module_object(
        &mut self,
        m: Rc<Module>,
        opts: &WasmCompileOpts,
        proto: Option<Handle>,
    ) -> Handle {
        let obj = self.realm.new_object_with_proto(proto);
        self.realm.set_native_state(obj, alloc::boxed::Box::new(m));
        self.wasm_set_opts(obj, opts);
        obj
    }

    /// Records compile options on `h` (a module object or reaction data).
    fn wasm_set_opts(&mut self, h: Handle, opts: &WasmCompileOpts) {
        if opts.js_string {
            self.realm
                .set_hidden_property(h, WASM_OPT_JS_STRING, NanBox::boolean(true));
        }
        if let Some(c) = &opts.string_consts {
            let v = self.new_str(c);
            self.realm.set_hidden_property(h, WASM_OPT_STR_CONSTS, v);
        }
    }

    /// The compile options recorded on `h`.
    fn wasm_opts_of(&self, h: Handle) -> WasmCompileOpts {
        WasmCompileOpts {
            js_string: self
                .realm
                .get_property(h, WASM_OPT_JS_STRING)
                .is_some_and(|v| v.as_boolean() == Some(true)),
            string_consts: self
                .realm
                .get_property(h, WASM_OPT_STR_CONSTS)
                .and_then(|v| v.as_handle())
                .and_then(|s| self.realm.string_value(Handle::from_raw(s))),
        }
    }

    /// The compile options of module object `v` (defaults for others).
    fn wasm_module_opts(&self, v: NanBox) -> WasmCompileOpts {
        v.as_handle()
            .map(|h| self.wasm_opts_of(Handle::from_raw(h)))
            .unwrap_or_default()
    }

    /// Reads a `WebAssemblyCompileOptions` dictionary (`builtins`,
    /// `importedStringConstants`); `undefined` is the defaults.
    pub(crate) fn wasm_compile_options(&mut self, v: NanBox) -> Result<WasmCompileOpts, ExecError> {
        let mut o = WasmCompileOpts::default();
        if v.is_undefined() || v.is_null() {
            return Ok(o);
        }
        let Some(h) = v
            .as_handle()
            .map(Handle::from_raw)
            .filter(|_| self.is_object_value(v))
        else {
            return Err(self.wasm_type_error("WebAssembly: compile options must be an object"));
        };
        let b = self.read_member(h, "builtins")?;
        if !b.is_undefined() {
            for x in self.wasm_sequence(b, "builtins")? {
                if self.coerce_to_string(x)? == "js-string" {
                    o.js_string = true;
                }
            }
        }
        let c = self.read_member(h, "importedStringConstants")?;
        if !c.is_undefined() && !c.is_null() {
            o.string_consts = Some(self.coerce_to_string(c)?);
        }
        Ok(o)
    }

    /// Compile-time checks of the imports `opts` provide: a builtin must
    /// exist and have exactly its type, a string constant must be an
    /// immutable `(ref null? extern)` global (`CompileError` otherwise).
    pub(crate) fn wasm_check_provided(
        &mut self,
        m: &Module,
        opts: &WasmCompileOpts,
    ) -> Result<(), ExecError> {
        use crate::wasm_rt::{CompType, RefType, StorageType};
        for imp in m.imports() {
            if !opts.provides(imp) {
                continue;
            }
            let ok = if opts.js_string && imp.module == "wasm:js-string" {
                let ImportDesc::Func(t) = imp.desc else {
                    return Err(self.wasm_compile_error("js-string builtin must be a function"));
                };
                let Some(i) = JS_STRING_BUILTINS.iter().position(|n| *n == imp.name) else {
                    return Err(self.wasm_compile_error("unknown js-string builtin"));
                };
                let ft = m.types().get(t as usize).cloned().unwrap_or_default();
                // `(ref null $a)` for `$a = (array (mut i16))` alone in its
                // recursion group.
                let is_i16_array = |vt: ValType| match vt {
                    ValType::Ref(RefType {
                        nullable: true,
                        heap: HeapType::DefArray(a),
                    }) => m.defs.get(a as usize).is_some_and(|d| {
                        d.is_final
                            && d.sup.is_none()
                            && m.rec_group.get(a as usize).is_some_and(|g| g.1 == 1)
                            && matches!(&d.comp, CompType::Array(f)
                                if f.mutable && f.storage == StorageType::I16)
                    }),
                    _ => false,
                };
                let e = ValType::EXTERNREF;
                let ne = ValType::Ref(RefType::non_null(HeapType::Extern));
                let i32t = ValType::I32;
                let (params, results): (&[Option<ValType>], &[ValType]) = match i {
                    0 => (&[Some(e)], &[i32t]),
                    1 => (&[Some(e)], &[ne]),
                    2 => (&[None, Some(i32t), Some(i32t)], &[ne]),
                    3 => (&[Some(e), None, Some(i32t)], &[i32t]),
                    4 | 5 => (&[Some(i32t)], &[ne]),
                    6 | 7 => (&[Some(e), Some(i32t)], &[i32t]),
                    8 => (&[Some(e)], &[i32t]),
                    9 => (&[Some(e), Some(e)], &[ne]),
                    10 => (&[Some(e), Some(i32t), Some(i32t)], &[ne]),
                    _ => (&[Some(e), Some(e)], &[i32t]),
                };
                ft.params.len() == params.len()
                    && ft.params.iter().zip(params).all(|(p, w)| match w {
                        Some(w) => p == w,
                        None => is_i16_array(*p),
                    })
                    && ft.results == results
            } else {
                matches!(imp.desc, ImportDesc::Global(gt)
                    if !gt.mutable
                        && matches!(gt.ty, ValType::Ref(RefType { heap: HeapType::Extern, .. })))
            };
            if !ok {
                return Err(self.wasm_compile_error("type mismatch"));
            }
        }
        Ok(())
    }

    /// Decodes, validates and checks `source` against compile options.
    fn wasm_compile_with(
        &mut self,
        source: NanBox,
        opts: &WasmCompileOpts,
    ) -> Result<Rc<Module>, ExecError> {
        let m = self.wasm_compile(source)?;
        self.wasm_check_provided(&m, opts)?;
        Ok(m)
    }

    /// The extern an engine-provided import resolves to: a builtin host
    /// function, or a string constant global.
    fn wasm_provided_import(
        &mut self,
        module: &Module,
        imp: &crate::wasm_rt::Import,
    ) -> Result<Extern, ExecError> {
        if let ImportDesc::Func(t) = imp.desc {
            let i = JS_STRING_BUILTINS
                .iter()
                .position(|n| *n == imp.name)
                .unwrap_or(0);
            let marker = NanBox::number(i as f64);
            let id = if let Some(id) = self.wasm.host_free.pop() {
                self.wasm.host_fns[id as usize] = (marker, FuncType::default());
                id
            } else {
                self.wasm.host_fns.push((marker, FuncType::default()));
                (self.wasm.host_fns.len() - 1) as u32
            };
            let a = self.wasm.store.alloc_host_func_for(module, t, id);
            return Ok(Extern::Func(a));
        }
        let s = self.new_str(&imp.name);
        let tok = self.wasm_extern_token(s);
        let g = GlobalType {
            ty: ValType::Ref(crate::wasm_rt::RefType::non_null(HeapType::Extern)),
            mutable: false,
        };
        let a = self
            .wasm
            .store
            .alloc_global(g, Val::ExternRef(Some(tok)))
            .map_err(|e| self.wasm_link_error(e.0))?;
        Ok(Extern::Global(a))
    }

    /// The JS string an `externref` argument holds, if it is one.
    fn wasm_arg_string(&self, v: Option<&Val>) -> Option<Handle> {
        let Some(Val::ExternRef(Some(t))) = v else {
            return None;
        };
        if t & anyref::TAG != 0 && t & anyref::TAG != anyref::HOST {
            return None;
        }
        let h = Handle::from_raw(self.wasm.externs.get(*t as usize)?.as_handle()?);
        self.realm.is_string_handle(h).then_some(h)
    }

    /// Runs JS String Builtin `i` (see [`JS_STRING_BUILTINS`]) with the
    /// polyfill's semantics: a failed check throws a
    /// `WebAssembly.RuntimeError` (an out-of-range code point a
    /// `RangeError`).
    fn wasm_js_string_builtin(&mut self, i: usize, a: &[Val]) -> Result<Vec<Val>, ExecError> {
        let fail = |me: &mut Self| me.wasm_runtime_error("js-string builtin: invalid argument");
        let u32_arg = |k: usize| match a.get(k) {
            Some(Val::I32(v)) => *v as u32,
            _ => 0,
        };
        let units = |me: &Self, h: Handle| -> Vec<u16> {
            let b = me.realm.string_bytes(h).unwrap_or_default();
            crate::wtf8::utf16_units(&b).collect()
        };
        let new_string = |me: &mut Self, u: &[u16]| -> Val {
            let h = me.realm.new_string_units(u);
            Val::ExternRef(Some(me.wasm_extern_token(NanBox::handle(h.to_raw()))))
        };
        // The i16 elements of an `(array (mut i16))` argument.
        let array = |v: Option<&Val>| -> Option<u32> {
            match v {
                Some(Val::AnyRef(Some(b))) if b & anyref::TAG == anyref::OBJ => Some(*b as u32),
                _ => None,
            }
        };
        let i32v = |x: u32| alloc::vec![Val::I32(x as i32)];
        match i {
            0 => Ok(i32v(u32::from(self.wasm_arg_string(a.first()).is_some()))),
            1 => match self.wasm_arg_string(a.first()) {
                Some(_) => Ok(alloc::vec![a[0]]),
                None => Err(fail(self)),
            },
            2 => {
                let (start, count) = (u32_arg(1) as u64, u32_arg(2) as u64);
                let Some(arr) = array(a.first()) else {
                    return Err(fail(self));
                };
                let data = self.wasm.store.gc_array_slots(arr).unwrap_or_default();
                if start + count > data.len() as u64 {
                    return Err(fail(self));
                }
                let u: Vec<u16> = data[start as usize..(start + count) as usize]
                    .iter()
                    .map(|x| *x as u16)
                    .collect();
                Ok(alloc::vec![new_string(self, &u)])
            }
            3 => {
                let start = u32_arg(2) as u64;
                let Some(h) = self.wasm_arg_string(a.first()) else {
                    return Err(fail(self));
                };
                let Some(arr) = array(a.get(1)) else {
                    return Err(fail(self));
                };
                let u = units(self, h);
                let len = self.wasm.store.gc_array_slots(arr).map_or(0, |d| d.len());
                if start + u.len() as u64 > len as u64 {
                    return Err(fail(self));
                }
                self.wasm.store.gc_array_write(
                    arr,
                    start as usize,
                    &u.iter().map(|x| u64::from(*x)).collect::<Vec<_>>(),
                );
                Ok(i32v(u.len() as u32))
            }
            4 => Ok(alloc::vec![new_string(self, &[u32_arg(0) as u16])]),
            5 => {
                let cp = u32_arg(0);
                if cp > 0x10_ffff {
                    let m = self.new_str("Invalid code point");
                    return Err(ExecError::Throw(self.make_error(N_RANGE_ERROR, Some(m))));
                }
                // (A lone surrogate code point is one unit.)
                let s: Vec<u16> = match char::from_u32(cp) {
                    Some(c) => {
                        let mut buf = [0u16; 2];
                        c.encode_utf16(&mut buf).to_vec()
                    }
                    None => alloc::vec![cp as u16],
                };
                Ok(alloc::vec![new_string(self, &s)])
            }
            6 | 7 => {
                let k = u32_arg(1) as usize;
                let Some(h) = self.wasm_arg_string(a.first()) else {
                    return Err(fail(self));
                };
                let u = units(self, h);
                let Some(&c) = u.get(k) else {
                    return Err(fail(self));
                };
                let mut v = u32::from(c);
                if i == 7
                    && (0xd800..0xdc00).contains(&c)
                    && let Some(&d) = u.get(k + 1)
                    && (0xdc00..0xe000).contains(&d)
                {
                    v = 0x10000 + ((u32::from(c) - 0xd800) << 10) + (u32::from(d) - 0xdc00);
                }
                Ok(i32v(v))
            }
            8 => match self.wasm_arg_string(a.first()) {
                Some(h) => Ok(i32v(self.realm.string_utf16_len(h).unwrap_or(0) as u32)),
                None => Err(fail(self)),
            },
            9 => {
                let (Some(x), Some(y)) = (
                    self.wasm_arg_string(a.first()),
                    self.wasm_arg_string(a.get(1)),
                ) else {
                    return Err(fail(self));
                };
                let mut u = units(self, x);
                u.extend(units(self, y));
                Ok(alloc::vec![new_string(self, &u)])
            }
            10 => {
                let (start, end) = (u32_arg(1) as usize, u32_arg(2) as usize);
                let Some(h) = self.wasm_arg_string(a.first()) else {
                    return Err(fail(self));
                };
                let u = units(self, h);
                if end < start {
                    return Ok(alloc::vec![new_string(self, &[])]);
                }
                let (s, e) = (start.min(u.len()), end.min(u.len()));
                Ok(alloc::vec![new_string(self, &u[s..e])])
            }
            11 => {
                let null = |v: Option<&Val>| matches!(v, Some(Val::ExternRef(None)));
                let x = self.wasm_arg_string(a.first());
                let y = self.wasm_arg_string(a.get(1));
                if (x.is_none() && !null(a.first())) || (y.is_none() && !null(a.get(1))) {
                    return Err(fail(self));
                }
                let eq = match (x, y) {
                    (Some(x), Some(y)) => self.realm.string_bytes(x) == self.realm.string_bytes(y),
                    (None, None) => true,
                    _ => false,
                };
                Ok(i32v(u32::from(eq)))
            }
            _ => {
                let (Some(x), Some(y)) = (
                    self.wasm_arg_string(a.first()),
                    self.wasm_arg_string(a.get(1)),
                ) else {
                    return Err(fail(self));
                };
                let (bx, by) = (
                    self.realm.string_bytes(x).unwrap_or_default(),
                    self.realm.string_bytes(y).unwrap_or_default(),
                );
                Ok(i32v(match crate::wtf8::cmp_utf16(&bx, &by) {
                    core::cmp::Ordering::Less => u32::MAX,
                    core::cmp::Ordering::Equal => 0,
                    core::cmp::Ordering::Greater => 1,
                }))
            }
        }
    }

    /// The decoded module behind `v` if it is a `WebAssembly.Module`.
    pub(crate) fn wasm_module_of(&self, v: NanBox) -> Option<Rc<Module>> {
        let h = Handle::from_raw(v.as_handle()?);
        self.realm.native_state::<Rc<Module>>(h).cloned()
    }

    /// Instantiates `module` against `imports_obj` and wraps the result in a
    /// `WebAssembly.Instance` (see [`build_wasm_instance`](Self::build_wasm_instance)).
    fn wasm_instance_object(
        &mut self,
        module: Rc<Module>,
        imports_obj: NanBox,
        opts: &WasmCompileOpts,
        proto: Option<Handle>,
    ) -> Result<Handle, ExecError> {
        let exports = self.build_wasm_instance(module, imports_obj, opts)?;
        let instance = self.realm.new_object_with_proto(proto);
        self.realm.set_hidden_property(
            instance,
            WASM_INSTANCE_EXPORTS,
            NanBox::handle(exports.to_raw()),
        );
        Ok(instance)
    }

    /// Instantiates `module`: resolves every import of the import object into
    /// the shared store (Exported Functions, `WebAssembly.Global`/`Memory`/
    /// `Table` objects link by address), instantiates the module once
    /// (segments, start function) and returns its exports object — a frozen,
    /// null-prototype object of live wrappers, in export order. Shared by
    /// `WebAssembly.instantiate`, the streaming entry points and
    /// `new WebAssembly.Instance`.
    pub(crate) fn build_wasm_instance(
        &mut self,
        module: Rc<Module>,
        imports_obj: NanBox,
        opts: &WasmCompileOpts,
    ) -> Result<Handle, ExecError> {
        self.wasm_marshal(|me| me.build_wasm_instance_inner(module, imports_obj, opts))
    }

    fn build_wasm_instance_inner(
        &mut self,
        module: Rc<Module>,
        imports_obj: NanBox,
        opts: &WasmCompileOpts,
    ) -> Result<Handle, ExecError> {
        // An import object must be an object when given, and is required
        // when the module has imports.
        if !imports_obj.is_undefined() && !self.is_object_value(imports_obj) {
            return Err(self.wasm_type_error("WebAssembly: the import object must be an object"));
        }
        if module.imports().iter().any(|i| !opts.provides(i)) && imports_obj.is_undefined() {
            return Err(self.wasm_type_error("WebAssembly: an import object is required"));
        }
        self.wasm_sync_limits();
        let mut externs = Vec::with_capacity(module.imports().len());
        for imp in module.imports() {
            externs.push(if opts.provides(imp) {
                self.wasm_provided_import(&module, imp)?
            } else {
                self.wasm_resolve_import(&module, imp, imports_obj)?
            });
        }
        let m2 = module.clone();
        let inst = match self
            .wasm_run(|store, host| Ok(store.instantiate_reentrant(m2, &externs, host)))?
        {
            Ok(Ok(i)) => i,
            Ok(Err(InstantiateError::Link(e))) => return Err(self.wasm_link_error(e.0)),
            Ok(Err(InstantiateError::Trap(e))) | Err(e) => {
                return Err(self.wasm_trap_to_js(&e));
            }
        };
        let exports = self.realm.new_object_with_proto(None);
        for ex in module.exports() {
            let Some(ext) = self.wasm.store.export(inst, &ex.name) else {
                continue;
            };
            let h = match ext {
                Extern::Func(a) => self.wasm_func_object(a),
                Extern::Global(a) => self.wasm_global_object(a),
                Extern::Memory(a) => self.wasm_memory_object(a),
                Extern::Table(a) => self.wasm_table_object(a),
                Extern::Tag(a) => self.wasm_tag_object(a),
            };
            self.realm
                .set_property(exports, &ex.name, NanBox::handle(h.to_raw()));
        }
        self.realm.freeze_object(exports);
        Ok(exports)
    }

    /// `WebAssembly.instantiate(source, importObject)`: a promise of
    /// `{ module, instance }` for bytes, or of the `Instance` alone for a
    /// `Module` (rejected, never thrown, on any failure).
    pub(crate) fn wasm_instantiate_promise(
        &mut self,
        source: NanBox,
        imports: NanBox,
        options: NanBox,
    ) -> Result<NanBox, ExecError> {
        // Bytes: copied now, compiled — and the import object read — in a
        // later job (the JS API compiles asynchronously), through the same
        // reaction the streaming entry points end with.
        if self.wasm_module_of(source).is_none()
            && let Some(bytes) = self.wasm_bytes(source)
        {
            let opts = match self.wasm_compile_options(options) {
                Ok(o) => o,
                Err(ExecError::Throw(err)) => {
                    let p = self.fresh_promise();
                    self.settle(p, err, false);
                    return Ok(NanBox::handle(p.to_raw()));
                }
                Err(e) => return Err(e),
            };
            let data = self.realm.new_object();
            self.wasm_set_opts(data, &opts);
            self.realm
                .set_hidden_property(data, WASM_STREAM_MODE, NanBox::boolean(true));
            self.realm
                .set_hidden_property(data, WASM_STREAM_IMPORTS, imports);
            let ab = self.array_buffer_from_bytes(&bytes);
            let p0 = self.promise_resolve(NanBox::handle(ab.to_raw()));
            let on_bytes = self.realm.new_bound_native(N_WASM_STREAM_BYTES, data);
            let p = self.register_then(
                p0,
                NanBox::handle(on_bytes.to_raw()),
                NanBox::undefined(),
                false,
            );
            return Ok(NanBox::handle(p.to_raw()));
        }
        let p = self.fresh_promise();
        let r = (|| -> Result<NanBox, ExecError> {
            let inst_proto = self.wasm_interface_proto("Instance");
            let m = self.wasm_module_of(source).ok_or_else(|| {
                self.wasm_type_error(
                    "WebAssembly.instantiate: argument must be a BufferSource or a WebAssembly.Module",
                )
            })?;
            let opts = self.wasm_module_opts(source);
            let i = self.wasm_instance_object(m, imports, &opts, inst_proto)?;
            Ok(NanBox::handle(i.to_raw()))
        })();
        match r {
            Ok(v) => self.settle(p, v, true),
            Err(ExecError::Throw(err)) => self.settle(p, err, false),
            Err(other) => return Err(other),
        }
        Ok(NanBox::handle(p.to_raw()))
    }

    // ----- the interface objects --------------------------------------------

    /// `WebAssembly.<name>.prototype` (the running realm's).
    fn wasm_interface_proto(&self, name: &str) -> Option<Handle> {
        let ns = Handle::from_raw(self.intrinsic_global("WebAssembly")?.as_handle()?);
        let ctor = Handle::from_raw(self.realm.get_property(ns, name)?.as_handle()?);
        let proto = self.realm.get_property(ctor, "prototype")?.as_handle()?;
        Some(Handle::from_raw(proto))
    }

    /// Installs the `WebAssembly` namespace's interface objects (called once
    /// the namespace and `Object.prototype` exist): each constructor's
    /// `prototype` with its `constructor` link, `Symbol.toStringTag`
    /// (`"WebAssembly.Memory"`, …), WebIDL attributes as accessors and
    /// operations as methods (enumerable, as WebIDL makes them), plus the
    /// `Module` statics and the namespace's own tag.
    pub(crate) fn wasm_install_js_api(&mut self, obj_proto: Handle) {
        let Some(ns) = self
            .current
            .get("WebAssembly")
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw)
        else {
            return;
        };
        self.realm.set_object_proto(ns, Some(obj_proto));
        self.install_to_string_tag(ns, "WebAssembly");
        // Namespace operations are enumerable (the interface objects are not).
        for op in [
            "validate",
            "compile",
            "instantiate",
            "compileStreaming",
            "instantiateStreaming",
            "promising",
        ] {
            if let Some(f) = self.realm.get_property(ns, op) {
                self.realm.delete_property(ns, op);
                self.realm.set_property(ns, op, f);
            }
        }
        // (name, [(accessor, getter id, setter id)], [(method, id, length)])
        type Accessor = (&'static str, u16, Option<u16>);
        type Method = (&'static str, u16, u32);
        let ifaces: [(&str, &[Accessor], &[Method]); 9] = [
            ("Module", &[], &[]),
            ("Function", &[], &[("type", N_WASM_FUNC_TYPE, 0)]),
            ("Suspending", &[], &[]),
            ("Tag", &[], &[("type", N_WASM_TAG_TYPE, 0)]),
            (
                "Exception",
                &[],
                &[("getArg", N_WASM_EXN_GETARG, 2), ("is", N_WASM_EXN_IS, 1)],
            ),
            (
                "Instance",
                &[("exports", N_WASM_INSTANCE_EXPORTS, None)],
                &[],
            ),
            (
                "Memory",
                &[("buffer", N_WASM_MEM_BUFFER_GET, None)],
                &[
                    ("grow", N_WASM_MEM_GROW, 1),
                    ("type", N_WASM_MEM_TYPE, 0),
                    ("toFixedLengthBuffer", N_WASM_MEM_TO_FIXED, 0),
                    ("toResizableBuffer", N_WASM_MEM_TO_RESIZABLE, 0),
                ],
            ),
            (
                "Table",
                &[("length", N_WASM_TABLE_LEN, None)],
                &[
                    ("get", N_WASM_TABLE_GET, 1),
                    ("set", N_WASM_TABLE_SET, 1),
                    ("grow", N_WASM_TABLE_GROW, 1),
                    ("type", N_WASM_TABLE_TYPE, 0),
                ],
            ),
            (
                "Global",
                &[("value", N_WASM_GLOBAL_GET, Some(N_WASM_GLOBAL_SET))],
                &[
                    ("valueOf", N_WASM_GLOBAL_GET, 0),
                    ("type", N_WASM_GLOBAL_TYPE, 0),
                ],
            ),
        ];
        for (name, accessors, methods) in ifaces {
            let Some(ctor) = self
                .realm
                .get_property(ns, name)
                .and_then(|v| v.as_handle())
                .map(Handle::from_raw)
            else {
                continue;
            };
            // `WebAssembly.Function` extends the global `Function` (its
            // prototype chains to `Function.prototype`).
            let js_function = (name == "Function")
                .then(|| self.current.get("Function").and_then(|v| v.as_handle()))
                .flatten()
                .map(Handle::from_raw);
            let parent = js_function
                .and_then(|f| self.realm.get_property(f, "prototype"))
                .and_then(|v| v.as_handle())
                .map_or(obj_proto, Handle::from_raw);
            let proto = self.realm.new_object_with_proto(Some(parent));
            self.realm
                .set_hidden_property(proto, "constructor", NanBox::handle(ctor.to_raw()));
            if let Some(f) = js_function {
                self.realm.set_object_proto(ctor, Some(f));
                self.install_fn_name_length(ctor, "Function", 2);
            }
            for &(attr, get_id, set_id) in accessors {
                let getter = self.realm.new_bound_native(get_id, proto);
                self.install_fn_name_length(getter, &alloc::format!("get {attr}"), 0);
                let setter = set_id.map_or(NanBox::undefined(), |id| {
                    let s = self.realm.new_bound_native(id, proto);
                    self.install_fn_name_length(s, &alloc::format!("set {attr}"), 1);
                    NanBox::handle(s.to_raw())
                });
                self.realm
                    .define_accessor(proto, attr, NanBox::handle(getter.to_raw()), setter);
            }
            for &(m, id, len) in methods {
                let f = self.realm.new_bound_native(id, proto);
                self.install_fn_name_length(f, m, len);
                self.realm
                    .set_property(proto, m, NanBox::handle(f.to_raw()));
            }
            self.install_to_string_tag(proto, &alloc::format!("WebAssembly.{name}"));
            self.realm
                .set_property(ctor, "prototype", NanBox::handle(proto.to_raw()));
            self.realm.mark_hidden(ctor, "prototype");
            self.realm.set_readonly_property(ctor, "prototype");
            self.realm.set_non_configurable_property(ctor, "prototype");
            if name == "Tag" {
                // `WebAssembly.JSTag`: the tag of JS values thrown through wasm.
                // (One object for the interpreter: a later realm shares the
                // first realm's.)
                let fresh = !self.wasm.tag_objs.contains_key(&self.wasm.js_tag);
                let jt = self.wasm_tag_object(self.wasm.js_tag);
                if fresh {
                    self.realm.set_object_proto(jt, Some(proto));
                }
                self.realm
                    .set_property(ns, "JSTag", NanBox::handle(jt.to_raw()));
                self.realm.mark_hidden(ns, "JSTag");
                self.realm.set_readonly_property(ns, "JSTag");
            }
            if name == "Exception" {
                self.install_fn_name_length(ctor, "Exception", 2);
            }
            if name == "Module" {
                // Source phase imports: `WebAssembly.Module` extends
                // `%AbstractModuleSource%` (whose `@@toStringTag` getter
                // answers "WebAssembly.Module" for a module).
                let (ams, ams_proto) = self.module_source_intrinsic();
                // (Built this early, before `Object.prototype` was linked.)
                if self.realm.object_proto(ams_proto).is_none() {
                    self.realm.set_object_proto(ams_proto, Some(obj_proto));
                }
                self.realm.set_object_proto(ctor, Some(ams));
                self.realm.set_object_proto(proto, Some(ams_proto));
                for (s, id, len) in [
                    ("exports", N_WASM_MODULE_EXPORTS, 1),
                    ("imports", N_WASM_MODULE_IMPORTS, 1),
                    ("customSections", N_WASM_MODULE_CUSTOM_SECTIONS, 2),
                ] {
                    let f = self.realm.new_native(id);
                    self.install_fn_name_length(f, s, len);
                    self.realm.set_property(ctor, s, NanBox::handle(f.to_raw()));
                }
            }
        }
    }

    /// `new WebAssembly.{Module,Instance,Memory,Table,Global}(…)`: the
    /// instance's prototype comes from `new_target` (so subclasses work),
    /// read before the arguments are.
    pub(crate) fn wasm_construct(
        &mut self,
        id: u16,
        callee: NanBox,
        new_target: NanBox,
        args: &[NanBox],
    ) -> Result<NanBox, ExecError> {
        let name = match id {
            N_WASM_MODULE => "Module",
            N_WASM_INSTANCE => "Instance",
            N_WASM_MEMORY => "Memory",
            N_WASM_TABLE => "Table",
            N_WASM_TAG => "Tag",
            N_WASM_EXCEPTION => "Exception",
            N_WASM_SUSPENDING => "Suspending",
            N_WASM_FUNCTION => "Function",
            _ => "Global",
        };
        let default = self.wasm_interface_proto(name);
        let proto = self.instance_proto_checked(new_target, callee, default)?;
        let arg = |i: usize| args.get(i).copied().unwrap_or(NanBox::undefined());
        let obj = match id {
            N_WASM_MODULE => {
                let opts = self.wasm_compile_options(arg(1))?;
                let m = self.wasm_compile_with(arg(0), &opts)?;
                return Ok(NanBox::handle(
                    self.wasm_module_object(m, &opts, proto).to_raw(),
                ));
            }
            N_WASM_INSTANCE => {
                let m = self.wasm_module_of(arg(0)).ok_or_else(|| {
                    self.wasm_type_error(
                        "WebAssembly.Instance: argument must be a WebAssembly.Module",
                    )
                })?;
                let opts = self.wasm_module_opts(arg(0));
                return Ok(NanBox::handle(
                    self.wasm_instance_object(m, arg(1), &opts, proto)?.to_raw(),
                ));
            }
            N_WASM_MEMORY => self.wasm_construct_memory(arg(0))?,
            N_WASM_TAG => self.wasm_construct_tag(arg(0))?,
            N_WASM_EXCEPTION => self.wasm_construct_exception(args)?,
            N_WASM_SUSPENDING => {
                let o = self.wasm_construct_suspending(arg(0))?;
                if let Some(h) = o.as_handle().map(Handle::from_raw) {
                    self.realm.set_object_proto(h, proto);
                }
                return Ok(o);
            }
            N_WASM_TABLE => self.wasm_construct_table(args)?,
            N_WASM_FUNCTION => self.wasm_construct_function(args)?,
            _ => self.wasm_construct_global(args)?,
        };
        // A fresh wrapper (a new store entity): give it `new_target`'s prototype.
        if let Some(h) = obj.as_handle().map(Handle::from_raw)
            && proto != default
        {
            self.realm.set_object_proto(h, proto);
        }
        Ok(obj)
    }

    /// The accessors and methods of `WebAssembly.{Instance,Memory,Table,
    /// Global}.prototype`, on their `this` (a `TypeError` for any other
    /// receiver).
    pub(crate) fn wasm_proto_call(
        &mut self,
        id: u16,
        this: NanBox,
        args: &[NanBox],
    ) -> Result<NanBox, ExecError> {
        if id == N_WASM_FUNC_TYPE {
            let Some(addr) = self.wasm_exported_func_addr(this) else {
                return Err(self.wasm_type_error("receiver is not a WebAssembly.Function"));
            };
            return Ok(self.wasm_func_type_reflect(addr));
        }
        let (slot, what) = match id {
            N_WASM_GLOBAL_GET | N_WASM_GLOBAL_SET | N_WASM_GLOBAL_TYPE => {
                (WASM_GLOBAL_ADDR, "Global")
            }
            N_WASM_MEM_BUFFER_GET
            | N_WASM_MEM_GROW
            | N_WASM_MEM_TYPE
            | N_WASM_MEM_TO_FIXED
            | N_WASM_MEM_TO_RESIZABLE => (WASM_MEM_ADDR, "Memory"),
            N_WASM_TAG_TYPE => (WASM_TAG_ADDR, "Tag"),
            N_WASM_INSTANCE_EXPORTS => (WASM_INSTANCE_EXPORTS, "Instance"),
            N_WASM_EXN_GETARG | N_WASM_EXN_IS => (WASM_EXN_ADDR, "Exception"),
            _ => (WASM_TABLE_ADDR, "Table"),
        };
        let Some(h) = this
            .as_handle()
            .map(Handle::from_raw)
            .filter(|h| self.realm.get_property(*h, slot).is_some())
        else {
            return Err(
                self.wasm_type_error(&alloc::format!("receiver is not a WebAssembly.{what}"))
            );
        };
        let arg0 = args.first().copied().unwrap_or(NanBox::undefined());
        match id {
            N_WASM_GLOBAL_GET => self.wasm_global_get(h),
            N_WASM_GLOBAL_SET => self.wasm_global_set(h, arg0),
            N_WASM_GLOBAL_TYPE | N_WASM_MEM_TYPE | N_WASM_TABLE_TYPE | N_WASM_TAG_TYPE => {
                Ok(self.wasm_type_reflect(id, h))
            }
            N_WASM_MEM_BUFFER_GET => {
                if let Some(addr) = self.wasm_obj_addr(h, WASM_MEM_ADDR)
                    && self.wasm.store.memory_shared_block(addr).is_some()
                {
                    return Ok(self.wasm_shared_buffer_refresh(h, addr));
                }
                Ok(self
                    .realm
                    .get_property(h, WASM_MEM_BUFFER)
                    .unwrap_or(NanBox::undefined()))
            }
            N_WASM_MEM_GROW => self.wasm_mem_grow(h, arg0),
            N_WASM_MEM_TO_FIXED => Ok(self.wasm_mem_to_buffer(h, false)),
            N_WASM_MEM_TO_RESIZABLE => Ok(self.wasm_mem_to_buffer(h, true)),
            N_WASM_EXN_GETARG | N_WASM_EXN_IS => {
                let exn = self.wasm_obj_addr(h, WASM_EXN_ADDR).unwrap_or(0);
                self.wasm_exn_method(id, exn, args)
            }
            N_WASM_INSTANCE_EXPORTS => Ok(self
                .realm
                .get_property(h, WASM_INSTANCE_EXPORTS)
                .unwrap_or(NanBox::undefined())),
            _ => self.wasm_table_native(id, h, args),
        }
    }

    /// `WebAssembly.Function.prototype.type()`: a fresh `{ parameters,
    /// results }` of the function's value-type names.
    fn wasm_func_type_reflect(&mut self, addr: u32) -> NanBox {
        let ty = self.wasm.store.func_type(addr).cloned().unwrap_or_default();
        self.wasm_func_type_obj(&ty, false)
    }

    /// A `FunctionType` dictionary `{ parameters, results }` (a tag's
    /// `{ parameters }` when `tag`).
    fn wasm_func_type_obj(&mut self, ty: &FuncType, tag: bool) -> NanBox {
        let obj = self.realm.new_object();
        let lists: &[(&str, &[ValType])] = if tag {
            &[("parameters", &ty.params)]
        } else {
            &[("parameters", &ty.params), ("results", &ty.results)]
        };
        for &(key, list) in lists {
            let names: Vec<NanBox> = list
                .iter()
                .map(|t| self.new_str(&val_type_name(*t)))
                .collect();
            let arr = self.realm.new_array(names);
            self.realm
                .set_property(obj, key, NanBox::handle(arr.to_raw()));
        }
        NanBox::handle(obj.to_raw())
    }

    /// A `GlobalType` dictionary `{ mutable, value }`.
    fn wasm_global_type_obj(&mut self, gt: GlobalType) -> NanBox {
        let obj = self.realm.new_object();
        self.realm
            .set_property(obj, "mutable", NanBox::boolean(gt.mutable));
        let v = self.new_str(&val_type_name(gt.ty));
        self.realm.set_property(obj, "value", v);
        NanBox::handle(obj.to_raw())
    }

    /// A `TableType` dictionary `{ address, element, maximum?, minimum }`.
    fn wasm_table_type_obj(&mut self, tt: &TableType) -> NanBox {
        let obj = self.realm.new_object();
        let a = self.new_str(if tt.addr64 { "i64" } else { "i32" });
        self.realm.set_property(obj, "address", a);
        let e = self.new_str(&val_type_name(tt.elem));
        self.realm.set_property(obj, "element", e);
        if let Some(m) = tt.max {
            let v = self.wasm_addr_to_js(m, tt.addr64);
            self.realm.set_property(obj, "maximum", v);
        }
        let v = self.wasm_addr_to_js(tt.min, tt.addr64);
        self.realm.set_property(obj, "minimum", v);
        NanBox::handle(obj.to_raw())
    }

    /// A `MemoryType` dictionary `{ address, maximum?, minimum, shared }`
    /// (sizes in pages).
    fn wasm_mem_type_obj(&mut self, mt: crate::wasm_rt::MemType) -> NanBox {
        let obj = self.realm.new_object();
        let a = self.new_str(if mt.addr64 { "i64" } else { "i32" });
        self.realm.set_property(obj, "address", a);
        if let Some(m) = mt.max {
            let v = self.wasm_addr_to_js(m, mt.addr64);
            self.realm.set_property(obj, "maximum", v);
        }
        let v = self.wasm_addr_to_js(mt.min, mt.addr64);
        self.realm.set_property(obj, "minimum", v);
        self.realm
            .set_property(obj, "shared", NanBox::boolean(mt.shared));
        NanBox::handle(obj.to_raw())
    }

    /// The type reflection of an import's or export's type (`type` of a
    /// `Module.imports`/`exports` descriptor).
    fn wasm_extern_type_obj(&mut self, t: &crate::wasm_rt::ExternType<'_>) -> NanBox {
        use crate::wasm_rt::ExternType as E;
        match t {
            E::Func(f) => self.wasm_func_type_obj(f, false),
            E::Tag(f) => self.wasm_func_type_obj(f, true),
            E::Global(g) => self.wasm_global_type_obj(*g),
            E::Table(tt) => self.wasm_table_type_obj(tt),
            E::Memory(m) => self.wasm_mem_type_obj(*m),
        }
    }

    /// `new WebAssembly.Function(type, callable)` (type reflection): a host
    /// function of `type` calling `callable`, returned as its Exported
    /// Function (so it links into imports and tables without a JS hop and
    /// `table.get` hands back this very object). `type` is a WebIDL
    /// `FunctionType` dictionary (`parameters` then `results`, both
    /// required sequences of value-type names); `callable` must be callable.
    fn wasm_construct_function(&mut self, args: &[NanBox]) -> Result<NanBox, ExecError> {
        if args.len() < 2 {
            return Err(self.wasm_type_error("WebAssembly.Function: expected 2 arguments"));
        }
        let desc = args[0];
        // A dictionary converts from `undefined`/`null` too (then a required
        // member is missing); any other non-object is a TypeError.
        let dh = if desc.is_undefined() || desc.is_null() {
            None
        } else {
            Some(
                desc.as_handle()
                    .map(Handle::from_raw)
                    .filter(|_| self.is_object_value(desc))
                    .ok_or_else(|| {
                        self.wasm_type_error("WebAssembly.Function: type must be an object")
                    })?,
            )
        };
        let mut lists: [Vec<ValType>; 2] = [Vec::new(), Vec::new()];
        for (i, key) in ["parameters", "results"].into_iter().enumerate() {
            let v = match dh {
                Some(h) => self.read_member(h, key)?,
                None => NanBox::undefined(),
            };
            if v.is_undefined() {
                return Err(self.wasm_type_error(&alloc::format!(
                    "WebAssembly.Function: type.{key} is required"
                )));
            }
            let what = alloc::format!("WebAssembly.Function: type.{key}");
            for e in self.wasm_sequence(v, &what)? {
                let s = self.coerce_to_string(e)?;
                let t = parse_val_type(&s).ok_or_else(|| {
                    self.wasm_type_error(&alloc::format!(
                        "WebAssembly.Function: invalid value type '{s}'"
                    ))
                })?;
                lists[i].push(t);
            }
        }
        let callable = args[1];
        if !callable
            .as_handle()
            .is_some_and(|h| self.is_callable(Handle::from_raw(h)))
        {
            return Err(self.wasm_type_error("WebAssembly.Function: callable must be a function"));
        }
        let [params, results] = lists;
        let ty = FuncType { params, results };
        let id = if let Some(id) = self.wasm.host_free.pop() {
            self.wasm.host_fns[id as usize] = (callable, FuncType::default());
            id
        } else {
            self.wasm.host_fns.push((callable, FuncType::default()));
            (self.wasm.host_fns.len() - 1) as u32
        };
        let a = self.wasm.store.alloc_host_func(ty, id);
        let ty = self.wasm.store.func_type(a).cloned().unwrap_or_default();
        let arity = ty.params.len() as u32;
        self.wasm.host_fns[id as usize].1 = ty;
        let f = self.wasm_func_object(a);
        // No module defines it, so it has no index to be named by: its
        // `name` is empty (as V8 has it); `length` is still the arity.
        self.install_fn_name_length(f, "", arity);
        Ok(NanBox::handle(f.to_raw()))
    }

    /// The type reflection proposal's `type()`: a fresh descriptor object,
    /// members in lexicographic order — `{ mutable, value }` for a `Global`,
    /// `{ address, maximum?, minimum, shared }` for a `Memory` (its current size),
    /// `{ address, element, maximum?, minimum }` for a `Table`, `{ parameters }` for a
    /// `Tag`.
    fn wasm_type_reflect(&mut self, id: u16, h: Handle) -> NanBox {
        match id {
            N_WASM_GLOBAL_TYPE => {
                let gt = self
                    .wasm_obj_addr(h, WASM_GLOBAL_ADDR)
                    .and_then(|a| self.wasm.store.global(a))
                    .map_or(
                        GlobalType {
                            ty: ValType::I32,
                            mutable: false,
                        },
                        |(gt, _)| gt,
                    );
                self.wasm_global_type_obj(gt)
            }
            N_WASM_MEM_TYPE => {
                let addr = self.wasm_obj_addr(h, WASM_MEM_ADDR).unwrap_or(u32::MAX);
                let shared = self.wasm.store.memory_shared_block(addr);
                let pages = match &shared {
                    Some(b) => b.len() / WASM_PAGE,
                    None => self
                        .realm
                        .get_property(h, WASM_MEM_PAGES)
                        .and_then(|v| v.as_number())
                        .unwrap_or(0.0) as usize,
                };
                self.wasm_mem_type_obj(crate::wasm_rt::MemType {
                    min: pages as u64,
                    max: self.wasm.store.memory_max(addr),
                    shared: shared.is_some(),
                    addr64: self.wasm.store.memory_addr64(addr),
                })
            }
            N_WASM_TABLE_TYPE => {
                let tt = self
                    .wasm_obj_addr(h, WASM_TABLE_ADDR)
                    .and_then(|a| self.wasm.store.table_info(a))
                    .unwrap_or(TableType {
                        elem: ValType::FUNCREF,
                        min: 0,
                        max: None,
                        addr64: false,
                    });
                self.wasm_table_type_obj(&tt)
            }
            _ => {
                let ty = self
                    .wasm_obj_addr(h, WASM_TAG_ADDR)
                    .and_then(|a| self.wasm.store.tag_type(a))
                    .cloned()
                    .unwrap_or_default();
                self.wasm_func_type_obj(&ty, true)
            }
        }
    }

    /// `WebAssembly.Module.exports(m)` / `imports(m)` /
    /// `customSections(m, name)`.
    pub(crate) fn wasm_module_static(
        &mut self,
        id: u16,
        m: NanBox,
        name: NanBox,
    ) -> Result<NanBox, ExecError> {
        let module = self.wasm_module_of(m).ok_or_else(|| {
            self.wasm_type_error("WebAssembly.Module: argument must be a WebAssembly.Module")
        })?;
        let kind = |k: u8| match k {
            0 => "function",
            1 => "table",
            2 => "memory",
            3 => "global",
            _ => "tag",
        };
        let mut out = Vec::new();
        match id {
            N_WASM_MODULE_EXPORTS => {
                let types = module.export_types();
                for ((n, k), t) in module.export_descriptors().into_iter().zip(&types) {
                    let obj = self.realm.new_object();
                    let nv = self.new_str(n);
                    self.realm.set_property(obj, "name", nv);
                    let kv = self.new_str(kind(k));
                    self.realm.set_property(obj, "kind", kv);
                    // Type reflection: `ModuleExportDescriptor : ExternType`.
                    let tv = self.wasm_extern_type_obj(t);
                    self.realm.set_property(obj, "type", tv);
                    out.push(NanBox::handle(obj.to_raw()));
                }
            }
            N_WASM_MODULE_IMPORTS => {
                let opts = self.wasm_module_opts(m);
                let types = module.import_types();
                for ((imp, (mo, n, k)), t) in module
                    .imports()
                    .iter()
                    .zip(module.import_descriptors())
                    .zip(&types)
                {
                    if opts.provides(imp) {
                        continue;
                    }
                    let obj = self.realm.new_object();
                    let mv = self.new_str(mo);
                    self.realm.set_property(obj, "module", mv);
                    let nv = self.new_str(n);
                    self.realm.set_property(obj, "name", nv);
                    let kv = self.new_str(kind(k));
                    self.realm.set_property(obj, "kind", kv);
                    let tv = self.wasm_extern_type_obj(t);
                    self.realm.set_property(obj, "type", tv);
                    out.push(NanBox::handle(obj.to_raw()));
                }
            }
            _ => {
                // Compared as code units: a lone surrogate matches nothing
                // (section names are well-formed UTF-8).
                let name = self.coerce_to_string_bytes(name)?;
                let Ok(name) = core::str::from_utf8(&name) else {
                    return Ok(NanBox::handle(self.realm.new_array(out).to_raw()));
                };
                let name = String::from(name);
                for bytes in module.custom_sections(&name) {
                    let ab = self.array_buffer_from_bytes(bytes);
                    out.push(NanBox::handle(ab.to_raw()));
                }
            }
        }
        Ok(NanBox::handle(self.realm.new_array(out).to_raw()))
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
        options: NanBox,
    ) -> Result<NanBox, ExecError> {
        let data = self.realm.new_object();
        match self.wasm_compile_options(options) {
            Ok(o) => self.wasm_set_opts(data, &o),
            Err(ExecError::Throw(err)) => {
                let p = self.fresh_promise();
                self.settle(p, err, false);
                return Ok(NanBox::handle(p.to_raw()));
            }
            Err(e) => return Err(e),
        }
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
        Ok(NanBox::handle(p.to_raw()))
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
        let opts = self.wasm_opts_of(data);
        if !instantiate {
            return self.make_wasm_module(v, &opts);
        }
        let imports = self
            .realm
            .get_property(data, WASM_STREAM_IMPORTS)
            .unwrap_or(NanBox::undefined());
        let m = self.wasm_compile_with(v, &opts)?;
        let mod_proto = self.wasm_interface_proto("Module");
        let module = self.wasm_module_object(m.clone(), &opts, mod_proto);
        let inst_proto = self.wasm_interface_proto("Instance");
        let instance = self.wasm_instance_object(m, imports, &opts, inst_proto)?;
        let result = self.realm.new_object();
        self.realm
            .set_property(result, "module", NanBox::handle(module.to_raw()));
        self.realm
            .set_property(result, "instance", NanBox::handle(instance.to_raw()));
        Ok(NanBox::handle(result.to_raw()))
    }

    /// The bytes of a JS `BufferSource` (WebIDL: an `ArrayBuffer` or an
    /// `ArrayBufferView` — a typed array or a `DataView` — over the view's
    /// span), copied out as the JS API's "get a copy of the buffer source".
    /// `None` for anything else (a plain array of numbers included).
    pub(crate) fn wasm_bytes(&self, v: NanBox) -> Option<Vec<u8>> {
        let h = Handle::from_raw(v.as_handle()?);
        // An ArrayBuffer object → the bytes of its backing store.
        if let Some(bytes_h) = self.array_buffer_bytes(h) {
            return Some(
                self.realm
                    .bytes_at(bytes_h)
                    .map(|b| b.to_vec_all())
                    .unwrap_or_default(),
            );
        }
        // A typed-array view → the underlying buffer's bytes for the view's span.
        if let Some(kind) = self.realm.typed_kind(h) {
            let buffer = self.realm.typed_buffer(h)?;
            let off = self.realm.typed_byte_offset(h).unwrap_or(0);
            let len = self.realm.typed_len(h).unwrap_or(0);
            let span = len * crate::realm::typed_elem_size(kind);
            let bytes = self.realm.bytes_at(buffer)?;
            return Some(bytes.to_vec(off, span).unwrap_or_default());
        }
        // A DataView → its window of the buffer (a length-tracking view runs
        // to the buffer's end).
        if let Some(buf) = self
            .realm
            .get_property(h, DATA_VIEW_BUF)
            .and_then(|b| b.as_handle())
            .map(Handle::from_raw)
        {
            let bytes = self.realm.bytes_at(self.array_buffer_bytes(buf)?)?;
            let num = |slot| {
                self.realm
                    .get_property(h, slot)
                    .and_then(|n| n.as_number())
                    .map(|n| n as usize)
            };
            let off = num(DATA_VIEW_OFF).unwrap_or(0).min(bytes.len());
            let end = num(DATA_VIEW_LEN).map_or(bytes.len(), |l| (off + l).min(bytes.len()));
            return Some(bytes.to_vec(off, end - off).unwrap_or_default());
        }
        None
    }
}
