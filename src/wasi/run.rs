//! Running a WASI command module on the engine's own store (no JS): what
//! `kataan wasm FILE.wasm` does.

use super::{MODULE, Wasi, func_index, func_type};
use crate::limits::WasmLimits;
use crate::wasm_rt::{
    Extern, ImportDesc, InstantiateError, Module, Store, Val, WasmRtError, lone_agent_atomic,
};
use std::string::{String, ToString};
use std::vec::Vec;

/// Why a module could not run to completion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunError {
    /// The bytes are not a valid module.
    Compile(String),
    /// An import is not a preview1 function (or has the wrong type).
    Link(String),
    /// Execution trapped.
    Trap(String),
    /// The module exports neither `_start` nor `_initialize`.
    NoEntry,
}

impl core::fmt::Display for RunError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            RunError::Compile(m) => write!(f, "invalid module: {m}"),
            RunError::Link(m) => write!(f, "link error: {m}"),
            RunError::Trap(m) => write!(f, "wasm trap: {m}"),
            RunError::NoEntry => f.write_str("the module exports no `_start` function"),
        }
    }
}

/// The trap message a `proc_exit` unwinds the guest with.
const EXIT: &str = "wasi proc_exit";

/// The limits a WASI program runs under by default: the engine's, without
/// a fuel budget (a command runs as long as it needs) and with deep
/// recursion allowed (the interpreter's frames live on the heap).
#[must_use]
pub fn default_limits() -> WasmLimits {
    WasmLimits {
        fuel: None,
        max_call_depth: 100_000,
        ..WasmLimits::default()
    }
}

/// Decodes, links and runs the command module `bytes` against `wasi`:
/// instantiates it with the preview1 imports and calls `_start` (a reactor's
/// `_initialize` when there is no `_start`). Returns the exit code: the
/// `proc_exit` argument, or 0 when `_start` returns.
///
/// # Errors
/// A [`RunError`] when the module is invalid, imports something other than
/// preview1, has no entry point, or traps.
pub fn run_module(bytes: &[u8], wasi: &mut Wasi, limits: WasmLimits) -> Result<i32, RunError> {
    let module = Module::decode_with_limits(bytes, &limits)
        .map_err(|e| RunError::Compile(e.0.to_string()))?;
    let mut store: Store<&Module> = Store::new(limits);
    let mut imports = Vec::new();
    for imp in module.imports() {
        let ImportDesc::Func(ty) = &imp.desc else {
            return Err(RunError::Link(std::format!(
                "unsupported import {}.{} (only functions are provided)",
                imp.module,
                imp.name
            )));
        };
        let idx = (imp.module == MODULE)
            .then(|| func_index(&imp.name))
            .flatten()
            .ok_or_else(|| {
                RunError::Link(std::format!("unknown import {}.{}", imp.module, imp.name))
            })?;
        let want = func_type(idx).unwrap_or_default();
        if module.types().get(*ty as usize) != Some(&want) {
            return Err(RunError::Link(std::format!(
                "import {}.{} has the wrong type",
                imp.module,
                imp.name
            )));
        }
        imports.push(Extern::Func(store.alloc_host_func(want, idx)));
    }
    let entry = module
        .export("_start")
        .map(|_| "_start")
        .or_else(|| module.export("_initialize").map(|_| "_initialize"));
    let mut mem: Option<u32> = None;
    let mut host = |id: usize, args: &[Val], store: &mut Store<&Module>| {
        if let Some(r) = lone_agent_atomic(id) {
            return Ok(r);
        }
        // The store is fresh, so the program is instance 0 (also while its
        // start function runs).
        let addr = match mem {
            Some(a) => a,
            None => match store.export(0, "memory") {
                Some(Extern::Memory(a)) => {
                    mem = Some(a);
                    a
                }
                _ => return Err(WasmRtError("wasi: the module exports no memory")),
            },
        };
        let bytes = store
            .memory_bytes_mut(addr)
            .ok_or(WasmRtError("wasi: memory unavailable"))?;
        wasi.call(id as u32, args, bytes)
            .map_err(|_| WasmRtError(EXIT))
    };
    let exited = |e: &WasmRtError, w: Option<i32>| (e.0 == EXIT).then_some(w).flatten();
    let inst = match store.instantiate_reentrant(&module, &imports, &mut host) {
        Ok(i) => i,
        Err(InstantiateError::Link(e)) => return Err(RunError::Link(e.0.to_string())),
        Err(InstantiateError::Trap(e)) => {
            return match exited(&e, wasi.exit_code()) {
                Some(code) => Ok(code),
                None => Err(RunError::Trap(e.0.to_string())),
            };
        }
    };
    let Some(name) = entry else {
        return Err(RunError::NoEntry);
    };
    let Some(Extern::Func(f)) = store.export(inst, name) else {
        return Err(RunError::NoEntry);
    };
    let r = store.invoke_reentrant(f, &[], &mut host);
    match r {
        Ok(_) => Ok(0),
        Err(e) => match exited(&e, wasi.exit_code()) {
            Some(code) => Ok(code),
            None => Err(RunError::Trap(e.0.to_string())),
        },
    }
}
