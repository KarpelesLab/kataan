//! The native half of `node:wasi` (`js/wasi.js`): a [`crate::wasi::Wasi`]
//! context held by a JS object, and the call bridge the generated
//! `wasiImport` functions use. A call runs against the bytes of the guest's
//! `WebAssembly.Memory` buffer, which is a live view of the instance's
//! memory while an import runs.

use crate::nanbox::NanBox;
use crate::nbexec::{Ctx, Interp};
use crate::wasi::{Wasi, WasiConfig, WasiInput, WasiOutput};
use crate::wasm_rt::Val;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::RefCell;

type Shared = Rc<RefCell<Wasi>>;

fn arg(args: &[NanBox], i: usize) -> NanBox {
    args.get(i).copied().unwrap_or(NanBox::undefined())
}

/// The strings of JS array `v`.
fn strings(cx: &mut Ctx<'_>, v: NanBox) -> Result<Vec<String>, NanBox> {
    let n = cx.array_len(v).unwrap_or(0);
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let e = cx.array_get(v, i);
        out.push(cx.to_string(e)?);
    }
    Ok(out)
}

/// `wasiCreate(handle, args, envPairs, preopenPairs)`: attaches a context to
/// the object `handle`. Pairs are flat `[k0, v0, k1, v1, …]` arrays.
fn wasi_create(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    super::permission::check(cx, super::permission::Scope::Wasi)?;
    let handle = arg(args, 0);
    let argv = strings(cx, arg(args, 1))?;
    let env = strings(cx, arg(args, 2))?;
    let pre = strings(cx, arg(args, 3))?;
    let cfg = WasiConfig {
        args: argv,
        env: env
            .chunks(2)
            .map(|p| (p[0].clone(), p.get(1).cloned().unwrap_or_default()))
            .collect(),
        preopens: pre
            .chunks(2)
            .map(|p| (p[0].clone(), p.get(1).cloned().unwrap_or_default().into()))
            .collect(),
        stdin: WasiInput::Inherit,
        stdout: WasiOutput::Callback(alloc::boxed::Box::new(super::stdio::write_stdout)),
        stderr: WasiOutput::Callback(alloc::boxed::Box::new(super::stdio::write_stderr)),
    };
    match Wasi::new(cfg) {
        Ok(w) => {
            let state: Shared = Rc::new(RefCell::new(w));
            cx.set_native_state(handle, state);
            Ok(NanBox::undefined())
        }
        Err(e) => {
            let err = cx.error(&alloc::format!("WASI preopen: {e}"));
            let code = cx.string("ENOENT");
            cx.set(err, "code", code);
            Err(err)
        }
    }
}

/// `wasiCall(handle, index, buffer, ...args)`: one preview1 call. An `i64`
/// argument arrives as a decimal string (the JS side turns the BigInt into
/// one). Returns the errno, or for `proc_exit` the exit code.
fn wasi_call(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let Some(w) = cx.native_state::<Shared>(arg(args, 0)).cloned() else {
        return Err(cx.type_error("not a WASI instance"));
    };
    let idx = cx.to_number(arg(args, 1))? as u32;
    let Some(ty) = crate::wasi::func_type(idx) else {
        return Err(cx.type_error("unknown WASI function"));
    };
    let mut vals = Vec::with_capacity(ty.params.len());
    for (i, t) in ty.params.iter().enumerate() {
        let v = arg(args, 3 + i);
        vals.push(if *t == crate::wasm_rt::ValType::I64 {
            let s = cx.to_string(v)?;
            let n = s
                .parse::<u64>()
                .or_else(|_| s.parse::<i64>().map(|n| n as u64))
                .unwrap_or(0);
            Val::I64(n as i64)
        } else {
            Val::I32(cx.to_number(v)? as i64 as i32)
        });
    }
    let buf = arg(args, 2);
    let run = |mem: &mut [u8]| w.borrow_mut().call(idx, &vals, mem);
    // No memory (not started yet, or an immutable buffer): the calls that
    // touch memory report EFAULT.
    let r = match cx.with_bytes_mut(buf, run) {
        Some(r) => r,
        None => w.borrow_mut().call(idx, &vals, &mut []),
    };
    Ok(match r {
        Ok(v) => match v.first() {
            Some(Val::I32(e)) => NanBox::number(f64::from(*e)),
            _ => NanBox::number(0.0),
        },
        Err(exit) => NanBox::number(f64::from(exit.0)),
    })
}

/// `wasiFuncs()`: `"name:sig,…"` for every preview1 function, in index
/// order (`sig` as in `crate::wasi`: `i` = i32, `I` = i64).
fn wasi_funcs(cx: &mut Ctx<'_>, _args: &[NanBox]) -> Result<NanBox, NanBox> {
    let list: Vec<String> = crate::wasi::func_names()
        .enumerate()
        .map(|(i, n)| {
            let sig: String = crate::wasi::func_type(i as u32)
                .map(|t| {
                    t.params
                        .iter()
                        .map(|p| {
                            if *p == crate::wasm_rt::ValType::I64 {
                                'I'
                            } else {
                                'i'
                            }
                        })
                        .collect()
                })
                .unwrap_or_default();
            alloc::format!("{n}:{sig}")
        })
        .collect();
    Ok(cx.string(&list.join(",")))
}

/// Adds the `node:wasi` primitives to the library host object `h`.
pub(super) fn install(interp: &mut Interp, h: crate::heap::Handle) {
    type Prim = fn(&mut Ctx<'_>, &[NanBox]) -> Result<NanBox, NanBox>;
    let prims: [(&str, u32, Prim); 3] = [
        ("wasiCreate", 4, wasi_create),
        ("wasiCall", 3, wasi_call),
        ("wasiFuncs", 0, wasi_funcs),
    ];
    for (name, len, f) in prims {
        let v = interp.register_fn(name, len, move |cx, _t, args| f(cx, args));
        interp.realm_mut().set_property(h, name, v);
    }
}
