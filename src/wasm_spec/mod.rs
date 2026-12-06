//! The WebAssembly spec-test harness: a `.wast` script runner for the official
//! WebAssembly test suite, driving the [`crate::wasm_rt`] engine.
//!
//! The suite is written in `.wast`: modules (text, `binary` or `quote` form)
//! interleaved with commands — `register`, `invoke`/`get` actions and the
//! assertions `assert_return`, `assert_trap`, `assert_exhaustion`,
//! `assert_invalid`, `assert_malformed`, `assert_unlinkable` and
//! `assert_uninstantiable` (and `assert_exception`), plus the threads
//! proposal's `thread`/`wait` (threads run cooperatively, see `Runner`). [`run_script`](crate::wasm_spec::run_script) executes a whole script against one
//! shared store (with the suite's `spectest` host module registered) and
//! reports the outcome of every command, so a test gate can track exactly which
//! assertions pass. Text modules are compiled by a complete WAT encoder
//! ([`wat_to_binary`](crate::wasm_spec::wat_to_binary)).
//!
//! Pure, safe `alloc`-only Rust.

mod numlit;
mod sexpr;
mod wat;

use crate::wasm_rt::{
    Extern, FuncType, GlobalType, Instance, InstantiateError, MemType, Module, Store, TableType,
    Val, ValType,
};
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use sexpr::Sx;

pub use wat::{
    F_BULK, F_EXCEPTIONS, F_FUNC_REFS, F_GC, F_MEMORY64, F_MULTI_MEMORY, F_MULTI_VALUE,
    F_REF_TYPES, F_SAT, F_SIGN_EXT, F_SIMD, F_THREADS,
};

/// A spec-test command over a single instantiated module.
#[derive(Clone, Debug, PartialEq)]
pub enum Assertion {
    /// `assert_return`: calling `func` with `args` yields exactly `expect`.
    Return {
        /// the exported function name
        func: &'static str,
        /// the call arguments
        args: Vec<Val>,
        /// the expected results
        expect: Vec<Val>,
    },
    /// `assert_trap`: calling `func` with `args` traps (errors).
    Trap {
        /// the exported function name
        func: &'static str,
        /// the call arguments
        args: Vec<Val>,
    },
    /// a bare `invoke`: call `func` for its side effects; a trap is an error.
    Invoke {
        /// the exported function name
        func: &'static str,
        /// the call arguments
        args: Vec<Val>,
    },
}

/// Runs every [`Assertion`] against a freshly-instantiated `module_bytes`.
///
/// # Errors
/// A description of the first failing command; on success the number of
/// assertions checked.
pub fn run_assertions(module_bytes: &[u8], asserts: &[Assertion]) -> Result<usize, String> {
    let module = Module::decode(module_bytes).map_err(|e| format!("decode failed: {}", e.0))?;
    let mut inst = Instance::new(&module).map_err(|e| format!("instantiate failed: {}", e.0))?;
    for (i, a) in asserts.iter().enumerate() {
        match a {
            Assertion::Return { func, args, expect } => {
                let got = inst
                    .call_export(func, args)
                    .map_err(|e| format!("assert {i}: {func} errored: {}", e.0))?;
                let exp: Vec<Expect> = expect.iter().map(|v| Expect::of(*v)).collect();
                if !results_match(&got, &exp, &|_| None) {
                    return Err(format!(
                        "assert {i}: {func}({args:?}) = {got:?}, expected {expect:?}"
                    ));
                }
            }
            Assertion::Trap { func, args } => {
                if inst.call_export(func, args).is_ok() {
                    return Err(format!("assert {i}: {func}({args:?}) did not trap"));
                }
            }
            Assertion::Invoke { func, args } => {
                inst.call_export(func, args)
                    .map_err(|e| format!("invoke {i}: {func} trapped: {}", e.0))?;
            }
        }
    }
    Ok(asserts.len())
}

/// Checks `assert_invalid`/`assert_malformed`: the bytes must fail to decode.
///
/// # Errors
/// If the module unexpectedly decoded successfully.
pub fn assert_invalid(module_bytes: &[u8]) -> Result<(), String> {
    if Module::decode(module_bytes).is_ok() {
        Err(String::from(
            "module decoded but was expected to be invalid",
        ))
    } else {
        Ok(())
    }
}

/// Compiles a WAT text module — `(module …)` or bare module fields — to a
/// binary WebAssembly module.
///
/// # Errors
/// A syntax error, an unknown instruction/identifier, or a malformed literal.
pub fn wat_to_binary(src: &str) -> Result<Vec<u8>, String> {
    wat::compile_source(src).map(|(b, _)| b)
}

/// The outcome of one script command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outcome {
    /// The 1-based source line of the command.
    pub line: u32,
    /// The command keyword (`module`, `assert_return`, …).
    pub kind: &'static str,
    /// Whether the command behaved as the script requires.
    pub passed: bool,
    /// The post-MVP feature bits (`F_*`) of the module the command exercised.
    pub features: u32,
    /// A diagnostic for a failure (empty on success).
    pub detail: String,
}

/// An expected result of `assert_return`.
#[derive(Clone, Debug)]
enum Expect {
    Exact(Val),
    F32Canonical,
    F32Arithmetic,
    F64Canonical,
    F64Arithmetic,
    AnyFuncRef,
    AnyExternRef,
    /// `(ref.null)`: a null of any hierarchy.
    AnyNull,
    /// `(ref.i31)`, `(ref.struct)`, `(ref.array)`, `(ref.eq)`, `(ref.any)`:
    /// a non-null internal reference of that kind.
    I31Ref,
    StructRef,
    ArrayRef,
    EqRef,
    AnyRef,
    Either(Vec<Expect>),
    /// A `v128` result checked lane by lane: the lane width in bits and, per
    /// lane, an exact pattern or a NaN class (`F32/F64Canonical/Arithmetic`).
    V128Lanes(u32, Vec<Expect>),
}

impl Expect {
    fn of(v: Val) -> Expect {
        Expect::Exact(v)
    }

    /// Whether `g` is this result; `obj` tells a struct (`Some(true)`) from
    /// an array (`Some(false)`) by store address.
    fn matches(&self, g: &Val, obj: &dyn Fn(u32) -> Option<bool>) -> bool {
        use crate::wasm_rt::anyref;
        let kind = |b: u64| -> u8 {
            match b & anyref::TAG {
                anyref::I31 => 1,
                anyref::OBJ => match obj(b as u32) {
                    Some(true) => 2,
                    Some(false) => 3,
                    None => 0,
                },
                anyref::HOST => 4,
                _ => 0,
            }
        };
        match (self, g) {
            (Expect::AnyNull, g) => g.is_null(),
            (Expect::I31Ref, Val::AnyRef(Some(b))) => kind(*b) == 1,
            (Expect::StructRef, Val::AnyRef(Some(b))) => kind(*b) == 2,
            (Expect::ArrayRef, Val::AnyRef(Some(b))) => kind(*b) == 3,
            (Expect::EqRef, Val::AnyRef(Some(b))) => matches!(kind(*b), 1..=3),
            (Expect::AnyRef, Val::AnyRef(Some(_))) => true,
            (Expect::Exact(Val::F32(e)), Val::F32(g)) => {
                // Legacy `Assertion` callers spell "any NaN" as a NaN value.
                if e.is_nan() && e.to_bits() == f32::NAN.to_bits() {
                    g.is_nan()
                } else {
                    e.to_bits() == g.to_bits()
                }
            }
            (Expect::Exact(Val::F64(e)), Val::F64(g)) => {
                if e.is_nan() && e.to_bits() == f64::NAN.to_bits() {
                    g.is_nan()
                } else {
                    e.to_bits() == g.to_bits()
                }
            }
            (Expect::Exact(e), g) => e == g,
            (Expect::F32Canonical, Val::F32(g)) => g.to_bits() & 0x7fff_ffff == 0x7fc0_0000,
            (Expect::F32Arithmetic, Val::F32(g)) => g.to_bits() & 0x7fc0_0000 == 0x7fc0_0000,
            (Expect::F64Canonical, Val::F64(g)) => {
                g.to_bits() & 0x7fff_ffff_ffff_ffff == 0x7ff8_0000_0000_0000
            }
            (Expect::F64Arithmetic, Val::F64(g)) => {
                g.to_bits() & 0x7ff8_0000_0000_0000 == 0x7ff8_0000_0000_0000
            }
            (Expect::AnyFuncRef, Val::FuncRef(Some(_))) => true,
            (Expect::AnyExternRef, Val::ExternRef(Some(_))) => true,
            (Expect::Either(alts), g) => alts.iter().any(|a| a.matches(g, obj)),
            (Expect::V128Lanes(bits, lanes), Val::V128(g)) => {
                lanes.iter().enumerate().all(|(i, e)| {
                    let lane = (g >> (bits * i as u32)) as u64;
                    let v = if *bits == 32 {
                        Val::F32(f32::from_bits(lane as u32))
                    } else {
                        Val::F64(f64::from_bits(lane))
                    };
                    match e {
                        // Exact float lanes compare bit patterns (NaN payloads too).
                        Expect::Exact(x) => x.to_slot() == v.to_slot(),
                        e => e.matches(&v, obj),
                    }
                })
            }
            _ => false,
        }
    }
}

fn results_match(got: &[Val], exp: &[Expect], obj: &dyn Fn(u32) -> Option<bool>) -> bool {
    got.len() == exp.len() && got.iter().zip(exp).all(|(g, e)| e.matches(g, obj))
}

type R<T> = Result<T, String>;

fn strs(items: &[Sx]) -> R<Vec<u8>> {
    let mut out = Vec::new();
    for it in items {
        match it {
            Sx::Str(s) => out.extend_from_slice(s),
            _ => return Err(String::from("expected a string")),
        }
    }
    Ok(out)
}

/// Parses an argument constant `(t.const v)` / `(ref.null t)` /
/// `(ref.extern n)`.
fn parse_val(s: &Sx) -> R<Val> {
    let l = s.list().ok_or("expected a constant")?;
    let head = l.first().and_then(Sx::atom).ok_or("expected a constant")?;
    let arg = l.get(1).and_then(Sx::atom);
    let need = || arg.ok_or_else(|| String::from("missing constant value"));
    Ok(match head {
        "i32.const" => Val::I32(numlit::parse_int(need()?, 32)? as u32 as i32),
        "i64.const" => Val::I64(numlit::parse_int(need()?, 64)? as i64),
        "f32.const" => Val::F32(f32::from_bits(numlit::parse_f32(need()?)?)),
        "f64.const" => Val::F64(f64::from_bits(numlit::parse_f64(need()?)?)),
        "ref.null" => match need()? {
            "func" | "nofunc" => Val::FuncRef(None),
            "extern" | "noextern" => Val::ExternRef(None),
            "exn" | "noexn" => Val::ExnRef(None),
            "any" | "eq" | "i31" | "struct" | "array" | "none" => Val::AnyRef(None),
            t => return Err(format!("bad ref.null type {t}")),
        },
        "ref.extern" => Val::ExternRef(Some(u64::from(numlit::parse_u32(need()?)?))),
        "ref.host" => Val::AnyRef(Some(crate::wasm_rt::anyref::internalize(u64::from(
            numlit::parse_u32(need()?)?,
        )))),
        "v128.const" => {
            let mut c = wat::Cur::new(l, 1);
            Val::V128(wat::v128_const(&mut c)?)
        }
        h => return Err(format!("unsupported constant {h}")),
    })
}

fn parse_expect(s: &Sx) -> R<Expect> {
    let l = s.list().ok_or("expected a result")?;
    let head = l.first().and_then(Sx::atom).unwrap_or("");
    let arg = l.get(1).and_then(Sx::atom);
    Ok(match (head, arg) {
        ("f32.const", Some("nan:canonical")) => Expect::F32Canonical,
        ("f32.const", Some("nan:arithmetic")) => Expect::F32Arithmetic,
        ("f64.const", Some("nan:canonical")) => Expect::F64Canonical,
        ("f64.const", Some("nan:arithmetic")) => Expect::F64Arithmetic,
        ("ref.func", _) => Expect::AnyFuncRef,
        ("ref.extern", None) => Expect::AnyExternRef,
        ("ref.null", None) => Expect::AnyNull,
        ("ref.i31", None) => Expect::I31Ref,
        ("ref.struct", None) => Expect::StructRef,
        ("ref.array", None) => Expect::ArrayRef,
        ("ref.eq", None) => Expect::EqRef,
        ("ref.any", None) => Expect::AnyRef,
        ("either", _) => Expect::Either(l[1..].iter().map(parse_expect).collect::<R<_>>()?),
        ("v128.const", Some(shape @ ("f32x4" | "f64x2")))
            if l[2..]
                .iter()
                .any(|x| x.atom().is_some_and(|a| a.starts_with("nan:"))) =>
        {
            let f32s = shape == "f32x4";
            let lanes = l[2..]
                .iter()
                .map(|x| {
                    let a = x.atom().ok_or("expected a lane")?;
                    Ok(match (f32s, a) {
                        (true, "nan:canonical") => Expect::F32Canonical,
                        (true, "nan:arithmetic") => Expect::F32Arithmetic,
                        (false, "nan:canonical") => Expect::F64Canonical,
                        (false, "nan:arithmetic") => Expect::F64Arithmetic,
                        (true, a) => Expect::Exact(Val::F32(f32::from_bits(numlit::parse_f32(a)?))),
                        (false, a) => {
                            Expect::Exact(Val::F64(f64::from_bits(numlit::parse_f64(a)?)))
                        }
                    })
                })
                .collect::<R<Vec<_>>>()?;
            Expect::V128Lanes(if f32s { 32 } else { 64 }, lanes)
        }
        _ => Expect::Exact(parse_val(s)?),
    })
}

/// A compiled module ready to instantiate, plus its feature bits.
struct Compiled {
    id: Option<String>,
    bytes: Vec<u8>,
    features: u32,
}

/// Why a module command failed, by phase.
enum ModErr {
    /// Text syntax error (malformed text).
    Syntax(String),
    /// Binary decode / validation error.
    Invalid(String),
    /// Import resolution failed.
    Link(String),
    /// Instantiation trapped.
    Trap(String),
}

impl ModErr {
    fn msg(&self) -> &str {
        match self {
            ModErr::Syntax(m) | ModErr::Invalid(m) | ModErr::Link(m) | ModErr::Trap(m) => m,
        }
    }
}

/// The script interpreter state: one store shared by every module, the
/// registry of named export sets, and the current/named instances.
///
/// Threads (`(thread $T (shared (module $M))* command*)`, the threads
/// proposal's scripts) run in the same store with a registry and names of
/// their own (only the `shared` modules and `spectest` are visible). They are
/// scheduled cooperatively and deterministically: a thread runs, to
/// completion, when a `(wait $T)` asks for it or when a running
/// `memory.atomic.wait` would block — then every not-yet-started thread
/// runs in turn until one notifies the waiter (else the wait times out).
/// Every sequentially consistent interleaving this produces is one the
/// scripts' checks admit.
struct Runner {
    store: Store<Rc<Module>>,
    registry: BTreeMap<String, Vec<(String, Extern)>>,
    named: BTreeMap<String, u32>,
    /// Module definitions (`(module definition $id …)`), by name.
    definitions: BTreeMap<String, Compiled>,
    current: Option<u32>,
    features: BTreeMap<u32, u32>,
    limits: crate::limits::WasmLimits,
    /// Every thread the script declared, in declaration order.
    threads: Vec<Thread>,
    /// Blocked `memory.atomic.wait`s: `(id, memory, byte address, woken)`.
    waiters: Vec<(u64, u32, u32, bool)>,
    next_waiter: u64,
    /// Outcomes of thread commands not yet handed to the caller.
    pending: Vec<Outcome>,
}

/// A script thread: its commands, its own registry and names, and whether
/// it has started (`Some(false)`: running) or finished (`Some(true)`).
struct Thread {
    name: String,
    cmds: Vec<Sx>,
    registry: BTreeMap<String, Vec<(String, Extern)>>,
    named: BTreeMap<String, u32>,
    state: Option<bool>,
}

impl Runner {
    fn new(limits: crate::limits::WasmLimits) -> R<Self> {
        let mut r = Runner {
            store: Store::new(limits),
            registry: BTreeMap::new(),
            named: BTreeMap::new(),
            definitions: BTreeMap::new(),
            current: None,
            features: BTreeMap::new(),
            limits,
            threads: Vec::new(),
            waiters: Vec::new(),
            next_waiter: 0,
            pending: Vec::new(),
        };
        r.register_spectest()?;
        Ok(r)
    }

    /// Runs `f` over the store with this runner as the re-entrant host: the
    /// store is moved out for the call and handed back to the runner around
    /// each host call (so a blocking wait can run other threads in it).
    fn with_store<T>(
        &mut self,
        f: impl FnOnce(&mut Store<Rc<Module>>, crate::wasm_rt::StoreHost<Rc<Module>>) -> T,
    ) -> T {
        let mut store = core::mem::replace(&mut self.store, Store::new(self.limits));
        let r = {
            let me: &mut Self = self;
            let mut host = |id: usize, args: &[Val], st: &mut Store<Rc<Module>>| {
                core::mem::swap(st, &mut me.store);
                let r = me.host_call(id, args);
                core::mem::swap(st, &mut me.store);
                r
            };
            f(&mut store, &mut host)
        };
        self.store = store;
        r
    }

    /// The host functions: `spectest`'s `print*` (no-ops) and the threads
    /// proposal's wait/notify.
    fn host_call(
        &mut self,
        id: usize,
        args: &[Val],
    ) -> Result<Vec<Val>, crate::wasm_rt::WasmRtError> {
        let arg = |i: usize| match args.get(i) {
            Some(Val::I32(v)) => *v as u32,
            _ => 0,
        };
        match id {
            crate::wasm_rt::HOST_ATOMIC_NOTIFY => {
                let (mem, ea, mut count) = (arg(0), arg(1), arg(2));
                let mut woken = 0;
                for w in &mut self.waiters {
                    if count == 0 {
                        break;
                    }
                    if !w.3 && w.1 == mem && w.2 == ea {
                        w.3 = true;
                        count -= 1;
                        woken += 1;
                    }
                }
                Ok(vec![Val::I32(woken)])
            }
            crate::wasm_rt::HOST_ATOMIC_WAIT => {
                let me = self.next_waiter;
                self.next_waiter += 1;
                self.waiters.push((me, arg(0), arg(1), false));
                let ok = loop {
                    if self.waiters.iter().any(|w| w.0 == me && w.3) {
                        break true;
                    }
                    let Some(t) = self.threads.iter().position(|t| t.state.is_none()) else {
                        break false;
                    };
                    self.run_thread(t);
                };
                self.waiters.retain(|w| w.0 != me);
                Ok(vec![Val::I32(if ok { 0 } else { 2 })])
            }
            _ => Ok(Vec::new()),
        }
    }

    /// Runs thread `t` to completion in its own context.
    fn run_thread(&mut self, t: usize) {
        self.threads[t].state = Some(false);
        let cmds = core::mem::take(&mut self.threads[t].cmds);
        let registry = core::mem::replace(
            &mut self.registry,
            core::mem::take(&mut self.threads[t].registry),
        );
        let named =
            core::mem::replace(&mut self.named, core::mem::take(&mut self.threads[t].named));
        let current = self.current.take();
        for c in &cmds {
            let o = self.command(c);
            self.pending.push(o);
        }
        self.threads[t].registry = core::mem::replace(&mut self.registry, registry);
        self.threads[t].named = core::mem::replace(&mut self.named, named);
        self.current = current;
        self.threads[t].state = Some(true);
    }

    /// `(thread $T (shared (module $M))* command*)`: declares the thread
    /// (it runs when waited for, or when a wait would block).
    fn declare_thread(&mut self, l: &[Sx]) -> R<()> {
        let name = l
            .get(1)
            .and_then(Sx::atom)
            .filter(|a| a.starts_with('$'))
            .ok_or("expected a thread name")?;
        let mut named = BTreeMap::new();
        let mut i = 2;
        while let Some(sh) = l.get(i).filter(|x| x.head() == Some("shared")) {
            for m in &sh.list().unwrap_or(&[])[1..] {
                let id = m
                    .list()
                    .filter(|ml| ml.first().and_then(Sx::atom) == Some("module"))
                    .and_then(|ml| ml.get(1))
                    .and_then(Sx::atom)
                    .ok_or("expected (module $name)")?;
                let inst = self.instance(Some(id))?;
                named.insert(String::from(id), inst);
            }
            i += 1;
        }
        let mut registry = BTreeMap::new();
        if let Some(st) = self.registry.get("spectest") {
            registry.insert(String::from("spectest"), st.clone());
        }
        self.threads.push(Thread {
            name: String::from(name),
            cmds: l[i..].to_vec(),
            registry,
            named,
            state: None,
        });
        Ok(())
    }

    fn register_spectest(&mut self) -> R<()> {
        use ValType::{F32, F64, I32, I64};
        let e = |x: crate::wasm_rt::WasmRtError| String::from(x.0);
        let mut ex: Vec<(String, Extern)> = Vec::new();
        let prints: [(&str, Vec<ValType>); 7] = [
            ("print", vec![]),
            ("print_i32", vec![I32]),
            ("print_i64", vec![I64]),
            ("print_f32", vec![F32]),
            ("print_f64", vec![F64]),
            ("print_i32_f32", vec![I32, F32]),
            ("print_f64_f64", vec![F64, F64]),
        ];
        for (i, (name, params)) in prints.into_iter().enumerate() {
            let a = self.store.alloc_host_func(
                FuncType {
                    params,
                    results: Vec::new(),
                },
                i as u32,
            );
            ex.push((String::from(name), Extern::Func(a)));
        }
        let globals = [
            ("global_i32", Val::I32(666)),
            ("global_i64", Val::I64(666)),
            ("global_f32", Val::F32(666.6)),
            ("global_f64", Val::F64(666.6)),
        ];
        for (name, v) in globals {
            let a = self
                .store
                .alloc_global(
                    GlobalType {
                        ty: v.val_type(),
                        mutable: false,
                    },
                    v,
                )
                .map_err(e)?;
            ex.push((String::from(name), Extern::Global(a)));
        }
        for (name, addr64) in [("table", false), ("table64", true)] {
            let t = self
                .store
                .alloc_table(
                    &TableType {
                        elem: ValType::FUNCREF,
                        min: 10,
                        max: Some(20),
                        addr64,
                    },
                    Val::FuncRef(None),
                )
                .map_err(e)?;
            ex.push((String::from(name), Extern::Table(t)));
        }
        let m = self
            .store
            .alloc_memory(MemType {
                min: 1,
                max: Some(2),
                shared: false,
                addr64: false,
            })
            .map_err(e)?;
        ex.push((String::from("memory"), Extern::Memory(m)));
        self.registry.insert(String::from("spectest"), ex);
        Ok(())
    }

    /// Compiles a `(module …)` form, adding the features the decoder sees.
    fn compile(&self, l: &[Sx]) -> Result<Compiled, ModErr> {
        let mut c = self.compile_raw(l)?;
        if let Ok(m) = Module::decode_with_limits(&c.bytes, &self.limits) {
            c.features |= m.features();
        }
        Ok(c)
    }

    /// Compiles a `(module …)` form (text, `binary` or `quote`).
    fn compile_raw(&self, l: &[Sx]) -> Result<Compiled, ModErr> {
        let mut i = 1;
        let id = match l.get(1).and_then(Sx::atom) {
            Some(a) if a.starts_with('$') => {
                i = 2;
                Some(String::from(a))
            }
            _ => None,
        };
        match l.get(i).and_then(Sx::atom) {
            Some("binary") => {
                let bytes = strs(&l[i + 1..]).map_err(ModErr::Syntax)?;
                Ok(Compiled {
                    id,
                    bytes,
                    features: 0,
                })
            }
            Some("quote") => {
                let src = strs(&l[i + 1..]).map_err(ModErr::Syntax)?;
                let src = String::from_utf8(src)
                    .map_err(|_| ModErr::Syntax(String::from("malformed UTF-8")))?;
                let items = sexpr::parse(&src).map_err(ModErr::Syntax)?;
                let (bytes, features) = if items.len() == 1 && items[0].head() == Some("module") {
                    let inner = items[0].list().unwrap_or(&[]);
                    let c = self.compile_raw(inner)?;
                    (c.bytes, c.features)
                } else {
                    wat::compile(&items).map_err(ModErr::Syntax)?
                };
                Ok(Compiled {
                    id,
                    bytes,
                    features,
                })
            }
            _ => {
                let (bytes, features) = wat::compile(&l[i..]).map_err(ModErr::Syntax)?;
                Ok(Compiled {
                    id,
                    bytes,
                    features,
                })
            }
        }
    }

    /// Decodes, links and instantiates a compiled module.
    fn instantiate(&mut self, c: &Compiled) -> Result<u32, ModErr> {
        let m = Module::decode_with_limits(&c.bytes, &self.limits)
            .map_err(|e| ModErr::Invalid(String::from(e.0)))?;
        let feats = c.features | m.features();
        let mut imports = Vec::with_capacity(m.imports().len());
        for imp in m.imports() {
            let ext = self
                .registry
                .get(&imp.module)
                .and_then(|ex| ex.iter().find(|(n, _)| *n == imp.name))
                .map(|(_, e)| *e)
                .ok_or_else(|| {
                    ModErr::Link(format!("unknown import {}.{}", imp.module, imp.name))
                })?;
            imports.push(ext);
        }
        let m = Rc::new(m);
        let inst = self
            .with_store(|st, host| st.instantiate_reentrant(m, &imports, host))
            .map_err(|e| match e {
                InstantiateError::Link(x) => ModErr::Link(String::from(x.0)),
                InstantiateError::Trap(x) => ModErr::Trap(String::from(x.0)),
            })?;
        self.features.insert(inst, feats);
        Ok(inst)
    }

    fn instance(&self, id: Option<&str>) -> R<u32> {
        match id {
            Some(id) => self
                .named
                .get(id)
                .copied()
                .ok_or_else(|| format!("unknown module {id}")),
            None => self
                .current
                .ok_or_else(|| String::from("no current module")),
        }
    }

    /// Runs an `(invoke …)` / `(get …)` action; returns its results and the
    /// feature bits of the instance it ran in.
    fn action(&mut self, a: &Sx) -> R<(Result<Vec<Val>, String>, u32)> {
        let l = a.list().ok_or("expected an action")?;
        let head = l.first().and_then(Sx::atom).ok_or("expected an action")?;
        let mut i = 1;
        let id = match l.get(1).and_then(Sx::atom) {
            Some(x) if x.starts_with('$') => {
                i = 2;
                Some(x)
            }
            _ => None,
        };
        let inst = self.instance(id)?;
        let feats = self.features.get(&inst).copied().unwrap_or(0);
        let name = match l.get(i) {
            Some(Sx::Str(s)) => String::from_utf8(s.clone()).map_err(|_| "bad export name")?,
            _ => return Err(String::from("expected an export name")),
        };
        match head {
            "invoke" => {
                let args = l[i + 1..].iter().map(parse_val).collect::<R<Vec<_>>>()?;
                let Some(Extern::Func(f)) = self.store.export(inst, &name) else {
                    return Err(format!("no exported function {name}"));
                };
                let r = self
                    .with_store(|st, host| st.invoke_reentrant(f, &args, host))
                    .map_err(|e| String::from(e.0));
                // (An uncaught exception is reported by its message.)
                self.store.take_exception();
                Ok((r, feats))
            }
            "get" => {
                let Some(Extern::Global(g)) = self.store.export(inst, &name) else {
                    return Err(format!("no exported global {name}"));
                };
                let v = self.store.global(g).map(|(_, v)| v).ok_or("bad global")?;
                Ok((Ok(vec![v]), feats))
            }
            _ => Err(format!("unknown action {head}")),
        }
    }

    /// Executes one top-level command.
    #[allow(clippy::too_many_lines)]
    fn command(&mut self, cmd: &Sx) -> Outcome {
        let line = cmd.line();
        let l = cmd.list().unwrap_or(&[]);
        let head = l.first().and_then(Sx::atom).unwrap_or("");
        let kind: &'static str = match head {
            "module" => "module",
            "register" => "register",
            "invoke" => "invoke",
            "get" => "get",
            "assert_return" => "assert_return",
            "assert_trap" => "assert_trap",
            "assert_exhaustion" => "assert_exhaustion",
            "assert_invalid" => "assert_invalid",
            "assert_malformed" => "assert_malformed",
            "assert_unlinkable" => "assert_unlinkable",
            "assert_uninstantiable" => "assert_uninstantiable",
            "assert_exception" => "assert_exception",
            "thread" => "thread",
            "wait" => "wait",
            _ => "unknown",
        };
        let mut out = Outcome {
            line,
            kind,
            passed: false,
            features: 0,
            detail: String::new(),
        };
        let res: R<()> = (|| {
            match kind {
                // `(module definition $id? …)`: compiled and validated,
                // not instantiated; `(module instance $i? $def)`
                // instantiates a definition.
                "module" if l.get(1).and_then(Sx::atom) == Some("definition") => {
                    let mut l2 = alloc::vec![l[0].clone()];
                    l2.extend_from_slice(&l[2..]);
                    let c = self.compile(&l2).map_err(|e| String::from(e.msg()))?;
                    out.features = c.features;
                    Module::decode_with_limits(&c.bytes, &self.limits)
                        .map_err(|e| String::from(e.0))?;
                    if let Some(id) = &c.id {
                        self.definitions.insert(id.clone(), c);
                    }
                    Ok(())
                }
                "module" if l.get(1).and_then(Sx::atom) == Some("instance") => {
                    let names: Vec<&str> = l[2..].iter().filter_map(Sx::atom).collect();
                    let (id, def) = match names.as_slice() {
                        [d] => (None, *d),
                        [i, d] => (Some(*i), *d),
                        _ => return Err(String::from("bad module instance")),
                    };
                    let c = self
                        .definitions
                        .get(def)
                        .ok_or("unknown module definition")?;
                    let c = Compiled {
                        id: id.map(String::from),
                        bytes: c.bytes.clone(),
                        features: c.features,
                    };
                    out.features = c.features;
                    let inst = self.instantiate(&c).map_err(|e| String::from(e.msg()))?;
                    if let Some(id) = &c.id {
                        self.named.insert(id.clone(), inst);
                    }
                    self.current = Some(inst);
                    Ok(())
                }
                "module" => {
                    let c = self.compile(l).map_err(|e| String::from(e.msg()))?;
                    out.features = c.features;
                    let inst = self.instantiate(&c).map_err(|e| String::from(e.msg()))?;
                    if let Some(id) = &c.id {
                        self.named.insert(id.clone(), inst);
                    }
                    self.current = Some(inst);
                    Ok(())
                }
                "register" => {
                    let name = match l.get(1) {
                        Some(Sx::Str(s)) => String::from_utf8(s.clone()).map_err(|_| "bad name")?,
                        _ => return Err(String::from("expected a name")),
                    };
                    let inst = self.instance(l.get(2).and_then(Sx::atom))?;
                    let m = self.store.instance_module(inst).ok_or("bad instance")?;
                    let names: Vec<String> = m.exports().iter().map(|e| e.name.clone()).collect();
                    let ex = names
                        .into_iter()
                        .filter_map(|n| self.store.export(inst, &n).map(|e| (n, e)))
                        .collect();
                    self.registry.insert(name, ex);
                    Ok(())
                }
                "invoke" | "get" => {
                    let (r, f) = self.action(cmd)?;
                    out.features = f;
                    r.map(|_| ())
                }
                "assert_return" => {
                    let (r, f) = self.action(l.get(1).ok_or("missing action")?)?;
                    out.features = f;
                    let exp = l[2..].iter().map(parse_expect).collect::<R<Vec<_>>>()?;
                    let got = r?;
                    let store = &self.store;
                    if results_match(&got, &exp, &|a| store.gc_is_struct(a)) {
                        Ok(())
                    } else {
                        Err(format!("got {got:?}, expected {exp:?}"))
                    }
                }
                "assert_trap" | "assert_exhaustion" | "assert_uninstantiable" => {
                    let target = l.get(1).ok_or("missing action")?;
                    // The trap must be the expected one (the engine's messages
                    // use the spec interpreter's wording).
                    let want = match l.get(2) {
                        Some(Sx::Str(m)) => String::from_utf8_lossy(m).into_owned(),
                        _ => String::new(),
                    };
                    let check = |got: &str| -> R<()> {
                        // (The reference interpreter sometimes appends
                        // detail, e.g. "uninitialized element 2".)
                        if got.starts_with(want.as_str()) || want.starts_with(got) {
                            Ok(())
                        } else {
                            Err(format!("trapped with {got:?}, expected {want:?}"))
                        }
                    };
                    if target.head() == Some("module") {
                        let c = self
                            .compile(target.list().unwrap_or(&[]))
                            .map_err(|e| String::from(e.msg()))?;
                        out.features = c.features;
                        match self.instantiate(&c) {
                            Err(ModErr::Trap(m)) => check(&m),
                            Err(e) => Err(format!("expected a trap, got {}", e.msg())),
                            Ok(_) => Err(String::from("module instantiated, expected a trap")),
                        }
                    } else {
                        let (r, f) = self.action(target)?;
                        out.features = f;
                        match r {
                            Err(m) => check(&m),
                            Ok(v) => Err(format!("returned {v:?}, expected a trap")),
                        }
                    }
                }
                "assert_exception" => {
                    let (r, f) = self.action(l.get(1).ok_or("missing action")?)?;
                    out.features = f;
                    match r {
                        Err(m) if m == crate::wasm_rt::EXCEPTION => Ok(()),
                        Err(m) => Err(format!("trapped with {m:?}, expected an exception")),
                        Ok(v) => Err(format!("returned {v:?}, expected an exception")),
                    }
                }
                "assert_invalid" | "assert_malformed" => {
                    let target = l.get(1).and_then(Sx::list).ok_or("missing module")?;
                    match self.compile(target) {
                        // An invalid module is well-formed text: a text-level
                        // rejection only satisfies `assert_malformed`.
                        Err(e) if kind == "assert_invalid" => {
                            Err(format!("text rejected: {}", e.msg()))
                        }
                        Err(_) => Ok(()),
                        Ok(c) => {
                            out.features = c.features;
                            match Module::decode_with_limits(&c.bytes, &self.limits) {
                                Err(_) => Ok(()),
                                Ok(_) => Err(String::from("module is valid")),
                            }
                        }
                    }
                }
                "assert_unlinkable" => {
                    let target = l.get(1).and_then(Sx::list).ok_or("missing module")?;
                    let c = self.compile(target).map_err(|e| String::from(e.msg()))?;
                    out.features = c.features;
                    match self.instantiate(&c) {
                        Err(ModErr::Link(_)) => Ok(()),
                        Err(e) => Err(format!("expected a link error, got {}", e.msg())),
                        Ok(_) => Err(String::from("module linked")),
                    }
                }
                "thread" => self.declare_thread(l),
                "wait" => {
                    let name = l.get(1).and_then(Sx::atom).ok_or("expected a thread")?;
                    let t = self
                        .threads
                        .iter()
                        .rposition(|t| t.name == name)
                        .ok_or_else(|| format!("unknown thread {name}"))?;
                    match self.threads[t].state {
                        None => self.run_thread(t),
                        // Waiting for a thread blocked further up this stack.
                        Some(false) => return Err(format!("thread {name} cannot finish")),
                        Some(true) => {}
                    }
                    Ok(())
                }
                _ => Err(format!("unknown command {head}")),
            }
        })();
        match res {
            Ok(()) => out.passed = true,
            Err(d) => out.detail = d,
        }
        out
    }
}

/// Runs a `.wast` script, returning the outcome of every command (in order).
/// Execution continues past failures; a failing `module` command leaves the
/// previous module current.
///
/// # Errors
/// Only if the script itself cannot be parsed into S-expressions.
pub fn run_script(src: &str, limits: &crate::limits::WasmLimits) -> Result<Vec<Outcome>, String> {
    let mut cmds = sexpr::parse(src)?;
    // A script that is just module fields is one implicit module.
    const FIELDS: [&str; 10] = [
        "type", "import", "func", "table", "memory", "global", "export", "start", "elem", "data",
    ];
    if cmds
        .first()
        .and_then(Sx::head)
        .is_some_and(|h| FIELDS.contains(&h))
    {
        let line = cmds[0].line();
        let mut items = vec![Sx::Atom(String::from("module"))];
        items.append(&mut cmds);
        cmds = vec![Sx::List(items, line)];
    }
    let mut r = Runner::new(*limits)?;
    let mut out = Vec::with_capacity(cmds.len());
    for c in &cmds {
        let o = r.command(c);
        out.append(&mut r.pending);
        out.push(o);
    }
    Ok(out)
}

/// The binary of every module a `.wast` script defines or asserts about
/// (`module`, and the module operand of `assert_invalid`, `assert_trap`, …)
/// that the text encoder accepts — valid or not. A corpus for robustness
/// testing of the decoder and validator.
///
/// # Errors
/// Only if the script itself cannot be parsed into S-expressions.
pub fn script_modules(src: &str) -> Result<Vec<Vec<u8>>, String> {
    let cmds = sexpr::parse(src)?;
    let r = Runner::new(crate::limits::WasmLimits::default())?;
    let mut out = Vec::new();
    for c in &cmds {
        let Some(l) = c.list() else { continue };
        let target = match c.head() {
            Some("module") => Some(l),
            Some(_) => l
                .get(1)
                .filter(|x| x.head() == Some("module"))
                .and_then(Sx::list),
            None => None,
        };
        if let Some(t) = target
            && let Ok(m) = r.compile_raw(t)
        {
            out.push(m.bytes);
        }
    }
    Ok(out)
}

/// Runs a `.wast` script and fails on its first failing command.
///
/// # Errors
/// A parse error, or the first failing command (with a diagnostic).
pub fn run_wast(src: &str) -> Result<usize, String> {
    let outcomes = run_script(src, &crate::limits::WasmLimits::default())?;
    let mut n = 0;
    for o in &outcomes {
        if !o.passed {
            return Err(format!("line {}: {} failed: {}", o.line, o.kind, o.detail));
        }
        if !matches!(o.kind, "module" | "register" | "thread" | "wait") {
            n += 1;
        }
    }
    Ok(n)
}

#[cfg(test)]
mod tests;
