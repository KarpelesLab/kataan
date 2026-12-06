//! Asynchronous child processes for `node:child_process` (`spawn`, and
//! `exec` / `execFile` over it) — ROADMAP §4.5.
//!
//! A child's output is read on threads of its own and delivered into the
//! event loop through a source ([`super::timers::open_source`]) as it
//! arrives: chunks of stdout / stderr, their ends, and the exit status. Its
//! stdin is fed by a writer thread from a queue the loop thread fills. The
//! JavaScript `ChildProcess` (in `js/child_process.js`) turns these into
//! streams and `exit` / `close` events.
//!
//! **No sandbox**: like Node without `--permission`, any program may run.

use super::node::make_buffer;
use crate::heap::Handle;
use crate::nanbox::NanBox;
use crate::nbexec::{Ctx, Interp};
use alloc::boxed::Box;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::cell::RefCell;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Sender};

/// What the child's threads report.
enum ChildEvent {
    /// A chunk of fd 1 or 2.
    Data(u8, Vec<u8>),
    /// fd 1 or 2 reached its end.
    End(u8),
    /// The exit code, or the terminating signal.
    Exit(Option<i32>, Option<String>),
}

std::thread_local! {
    /// The stdin queues of the running children, by source id.
    static STDIN: RefCell<HashMap<u64, Sender<Vec<u8>>>> = RefCell::new(HashMap::new());
}

fn arg(args: &[NanBox], i: usize) -> NanBox {
    args.get(i).copied().unwrap_or(NanBox::undefined())
}

/// `spawnAsync(file, args, { cwd, env, stdio }, onEvent)` — starts a child
/// and returns `{ pid, id }` (`id` names it for `childWrite` / `childEnd` /
/// `refSource`), or `{ error }` when it could not start. `onEvent` is called
/// on the loop thread as `("data", fd, buffer)`, `("end", fd)` and
/// `("exit", code, signal)`.
fn spawn_async(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let file = cx.to_string(arg(args, 0))?;
    let list = arg(args, 1);
    let opts = arg(args, 2);
    let on_event = arg(args, 3);
    let mut cmd = Command::new(&file);
    for i in 0..cx.array_len(list).unwrap_or(0) {
        let v = cx.array_get(list, i);
        cmd.arg(cx.to_string(v)?);
    }
    let get = |cx: &mut Ctx<'_>, k: &str| -> NanBox {
        if cx.is_object(opts) {
            cx.get(opts, k).unwrap_or(NanBox::undefined())
        } else {
            NanBox::undefined()
        }
    };
    let cwd = get(cx, "cwd");
    if !cwd.is_undefined() && !cwd.is_null() {
        cmd.current_dir(cx.to_string(cwd)?);
    }
    let env = get(cx, "env");
    if cx.is_array(env) {
        cmd.env_clear();
        for i in 0..cx.array_len(env).unwrap_or(0) {
            let pair = cx.array_get(env, i);
            let k = cx.array_get(pair, 0);
            let v = cx.array_get(pair, 1);
            let (k, v) = (cx.to_string(k)?, cx.to_string(v)?);
            cmd.env(k, v);
        }
    }
    let stdio = get(cx, "stdio");
    let mut modes = [
        String::from("pipe"),
        String::from("pipe"),
        String::from("pipe"),
    ];
    for (i, m) in modes.iter_mut().enumerate() {
        let v = cx.array_get(stdio, i);
        if !v.is_undefined() && !v.is_null() {
            *m = cx.to_string(v)?;
        }
    }
    let pick = |m: &str| match m {
        "inherit" => Stdio::inherit(),
        "ignore" => Stdio::null(),
        _ => Stdio::piped(),
    };
    cmd.stdin(pick(&modes[0]));
    cmd.stdout(pick(&modes[1]));
    cmd.stderr(pick(&modes[2]));
    if modes.iter().any(|m| m == "inherit") {
        // The child writes to the real stdio: what the program printed so
        // far goes first.
        let out = cx.take_output();
        super::stdio::write_stdout(out.as_bytes());
        super::stdio::flush();
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let res = cx.new_object();
            let err = super::fs::spawn_error(cx, &e, &file);
            cx.set(res, "error", err);
            return Ok(res);
        }
    };
    let pid = child.id();
    let cb = cx.persist(on_event);
    let sender = super::timers::open_source(move |cx, ev| match ev {
        super::timers::SourceEvent::Data(b) => {
            let Ok(ev) = b.downcast::<ChildEvent>() else {
                return Ok(());
            };
            let f = cx.persistent(cb);
            let u = NanBox::undefined();
            let call_args = match *ev {
                ChildEvent::Data(fd, bytes) => {
                    let kind = cx.string("data");
                    let buf = make_buffer(cx, &bytes)?;
                    alloc::vec![kind, NanBox::number(f64::from(fd)), buf]
                }
                ChildEvent::End(fd) => {
                    let kind = cx.string("end");
                    alloc::vec![kind, NanBox::number(f64::from(fd))]
                }
                ChildEvent::Exit(code, signal) => {
                    let kind = cx.string("exit");
                    let code = code.map_or(NanBox::null(), |c| NanBox::number(f64::from(c)));
                    let sig = match signal {
                        Some(s) => cx.string(&s),
                        None => NanBox::null(),
                    };
                    alloc::vec![kind, code, sig]
                }
            };
            cx.call(f, u, &call_args).map(|_| ())
        }
        super::timers::SourceEvent::Closed => {
            cx.release_persistent(cb);
            Ok(())
        }
    });
    let id = sender.id();

    // stdout / stderr readers.
    fn pump(mut r: impl Read + Send + 'static, fd: u8, s: super::timers::LoopSender) {
        std::thread::spawn(move || {
            let mut buf = alloc::vec![0u8; 65536];
            loop {
                match r.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if !s.send(Box::new(ChildEvent::Data(fd, buf[..n].to_vec()))) {
                            return;
                        }
                    }
                }
            }
            s.send(Box::new(ChildEvent::End(fd)));
        });
    }
    if let Some(out) = child.stdout.take() {
        pump(out, 1, sender.clone());
    }
    if let Some(err) = child.stderr.take() {
        pump(err, 2, sender.clone());
    }
    // stdin writer.
    if let Some(mut sin) = child.stdin.take() {
        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        STDIN.with(|m| m.borrow_mut().insert(id, tx));
        std::thread::spawn(move || {
            for chunk in rx {
                if sin.write_all(&chunk).is_err() {
                    break;
                }
            }
        });
    }
    // The waiter.
    std::thread::spawn(move || {
        let status = child.wait();
        let (code, signal) = match status {
            Ok(st) => {
                #[cfg(unix)]
                let sig = {
                    use std::os::unix::process::ExitStatusExt;
                    st.signal().map(super::fs::signal_name)
                };
                #[cfg(not(unix))]
                let sig: Option<String> = None;
                (st.code(), sig)
            }
            Err(_) => (None, None),
        };
        sender.send(Box::new(ChildEvent::Exit(code, signal)));
    });

    let res = cx.new_object();
    cx.set(res, "pid", NanBox::number(f64::from(pid)));
    cx.set(res, "id", NanBox::number(id as f64));
    Ok(res)
}

/// `childWrite(id, data)` — queues bytes for the child's stdin; `false` when
/// its stdin is closed.
fn child_write(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let id = cx.to_number(arg(args, 0))? as u64;
    let v = arg(args, 1);
    let data = if cx.type_of(v) == "string" {
        cx.to_string(v)?.into_bytes()
    } else {
        super::node::read_bytes(cx, v)
    };
    let ok = STDIN.with(|m| m.borrow().get(&id).is_some_and(|tx| tx.send(data).is_ok()));
    Ok(NanBox::boolean(ok))
}

/// `childEnd(id)` — closes the child's stdin once what is queued is written.
fn child_end(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let id = cx.to_number(arg(args, 0))? as u64;
    STDIN.with(|m| m.borrow_mut().remove(&id));
    Ok(NanBox::undefined())
}

/// `childKill(pid, signal)` — sends `signal` (a name such as `"SIGTERM"`, or
/// a number) to process `pid`; returns whether it was delivered.
fn child_kill(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let pid = cx.to_number(arg(args, 0))?;
    let sig = arg(args, 1);
    let sig = if sig.is_undefined() || sig.is_null() {
        "TERM".to_string()
    } else {
        let s = cx.to_string(sig)?;
        s.strip_prefix("SIG").map_or(s.clone(), ToString::to_string)
    };
    if !(pid >= 1.0 && pid.fract() == 0.0) {
        return Ok(NanBox::boolean(false));
    }
    // Without libc (and with no `unsafe`), the portable route to kill(2) on
    // Unix is the `kill` utility.
    #[cfg(unix)]
    let ok = Command::new("kill")
        .arg("-s")
        .arg(&sig)
        .arg(alloc::format!("{}", pid as u64))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    // Windows has no signals: any of them ends the process (`taskkill`).
    #[cfg(not(unix))]
    let ok = {
        let _ = sig;
        Command::new("taskkill")
            .args(["/PID", &alloc::format!("{}", pid as u64), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    };
    Ok(NanBox::boolean(ok))
}

/// Adds the asynchronous child-process primitives to the host object `h`.
pub(super) fn install(interp: &mut Interp, h: Handle) {
    type Prim = fn(&mut Ctx<'_>, &[NanBox]) -> Result<NanBox, NanBox>;
    let prims: [(&str, u32, Prim); 4] = [
        ("spawnAsync", 4, spawn_async),
        ("childWrite", 2, child_write),
        ("childEnd", 1, child_end),
        ("childKill", 2, child_kill),
    ];
    for (name, len, f) in prims {
        let v = interp.register_fn(name, len, move |cx, _t, args| f(cx, args));
        interp.realm_mut().set_property(h, name, v);
    }
}
