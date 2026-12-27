//! Node-compat builtins (ROADMAP §4.5): the pure, no-I/O parts of Node's core
//! module surface — `Buffer`, `path`, `os`, `util`, `querystring` — plus a
//! minimal `process` global and a `require('node:...')` shim.
//!
//! Built entirely on the §4.0 embedding API ([`Interp::register_fn`] /
//! [`Interp::register_global_constructor`] / [`Ctx`]). No engine internals are
//! reached from the host closures; everything a builtin needs (`Uint8Array`,
//! `Reflect.construct`, `JSON`, `Array.from`, `Object.prototype.toString`, …) is
//! read back out of the realm's own globals at call time.
//!
//! ## `Buffer` — a real `Uint8Array` subclass
//!
//! `Buffer` is installed as a plain function whose `prototype`'s `[[Prototype]]`
//! is `Uint8Array.prototype`, and every instance is produced by
//! `Reflect.construct(Uint8Array, [...], Buffer)` — so a `Buffer` genuinely *is*
//! a byte-backed `Uint8Array` (index access, `.length`, `instanceof Uint8Array`
//! all work) and the Buffer-specific methods live once on `Buffer.prototype`,
//! with **no per-instance property pollution**. `.slice`/`.subarray` share the
//! backing store like Node; the byte-producing statics copy.
//!
//! ## Exposure
//!
//! `path`/`os`/`util`/`querystring` are installed as globals, and additionally
//! reachable through a global `require('node:path' | 'path' | …)` /
//! `require('buffer').Buffer` shim for plain scripts. Real CommonJS modules
//! (and `import "node:path"` from ESM) go through the loader in
//! [`super::cjs`], which exposes the same objects as `node:` builtins.
//! `Buffer` and `process` are genuine globals.

use crate::heap::Handle;
use crate::nanbox::NanBox;
use crate::nbexec::{Ctx, Interp};
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

/// Install the §4.5 Node-compat surface into `interp`.
pub fn install(interp: &mut Interp) {
    // (Errors as V8 shapes them: an own `stack` each.)
    interp.set_v8_error_stack(true);
    super::buffer::install(interp);
    install_path(interp);
    install_os(interp);
    install_util(interp);
    install_querystring(interp);
    install_process(interp);
    install_require(interp);
}

// ---------------------------------------------------------------------------
// small install-time helpers (only a `&mut Interp` — no `Ctx` yet)
// ---------------------------------------------------------------------------

/// A fresh namespace object handle.
fn new_ns(interp: &mut Interp) -> Handle {
    interp.realm_mut().new_object()
}

/// A heap string value.
fn str_val(interp: &mut Interp, s: &str) -> NanBox {
    NanBox::handle(interp.realm_mut().new_string(s).to_raw())
}

/// Register a host function and install it as a property `name` of `obj`.
fn set_fn<F>(interp: &mut Interp, obj: Handle, name: &str, length: u32, f: F)
where
    F: FnMut(&mut Ctx<'_>, NanBox, &[NanBox]) -> Result<NanBox, NanBox> + 'static,
{
    let v = interp.register_fn(name, length, f);
    interp.realm_mut().set_property(obj, name, v);
}

/// Install a string-valued property.
fn set_str(interp: &mut Interp, obj: Handle, name: &str, s: &str) {
    let v = str_val(interp, s);
    interp.realm_mut().set_property(obj, name, v);
}

/// Install a number-valued property.
fn set_num(interp: &mut Interp, obj: Handle, name: &str, n: f64) {
    interp
        .realm_mut()
        .set_property(obj, name, NanBox::number(n));
}

/// Bind `handle` as a global named `name`.
fn declare(interp: &mut Interp, name: &str, handle: Handle) {
    interp.declare_global(name, NanBox::handle(handle.to_raw()));
}

// ---------------------------------------------------------------------------
// runtime arg helpers (inside host closures — only `Ctx`)
// ---------------------------------------------------------------------------

#[inline]
fn arg(args: &[NanBox], i: usize) -> NanBox {
    args.get(i).copied().unwrap_or(NanBox::undefined())
}

/// A required string arg (coerced), defaulting to `""` when absent/undefined.
fn str_arg(cx: &mut Ctx<'_>, args: &[NanBox], i: usize) -> Result<String, NanBox> {
    let v = arg(args, i);
    if v.is_undefined() {
        Ok(String::new())
    } else {
        cx.to_string(v)
    }
}

// Buffer lives in `super::buffer`; these re-exports keep the older paths
// (`child`, `dgram`, `net`: all need the module loader).
use super::buffer::hexval;
#[cfg(feature = "module")]
pub(crate) use super::buffer::{make_buffer, read_bytes};

// ===========================================================================
// path (POSIX)
// ===========================================================================

/// The process working directory (`/` when `std` is unavailable).
fn cwd() -> String {
    #[cfg(feature = "std")]
    {
        std::env::current_dir()
            .ok()
            .and_then(|p| p.to_str().map(ToString::to_string))
            .unwrap_or_else(|| "/".to_string())
    }
    #[cfg(not(feature = "std"))]
    {
        "/".to_string()
    }
}

fn path_normalize(p: &str) -> String {
    if p.is_empty() {
        return ".".to_string();
    }
    let is_abs = p.starts_with('/');
    let trailing = p.ends_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for seg in p.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if !parts.is_empty() && *parts.last().unwrap() != ".." {
                    parts.pop();
                } else if !is_abs {
                    parts.push("..");
                }
            }
            s => parts.push(s),
        }
    }
    let mut res = parts.join("/");
    if res.is_empty() && !is_abs {
        res = ".".to_string();
    }
    if is_abs {
        res = format!("/{res}");
    } else if trailing && !res.is_empty() && !res.ends_with('/') {
        res.push('/');
    }
    if is_abs && trailing && res.len() > 1 && !res.ends_with('/') {
        res.push('/');
    }
    res
}

fn path_join(parts: &[String]) -> String {
    let joined = parts
        .iter()
        .filter(|s| !s.is_empty())
        .cloned()
        .collect::<Vec<_>>()
        .join("/");
    if joined.is_empty() {
        ".".to_string()
    } else {
        path_normalize(&joined)
    }
}

fn path_resolve(parts: &[String]) -> String {
    let mut resolved = String::new();
    let mut abs = false;
    for p in parts.iter().rev() {
        if p.is_empty() {
            continue;
        }
        resolved = if resolved.is_empty() {
            p.clone()
        } else {
            format!("{p}/{resolved}")
        };
        if p.starts_with('/') {
            abs = true;
            break;
        }
    }
    if !abs {
        let c = cwd();
        resolved = if resolved.is_empty() {
            c
        } else {
            format!("{c}/{resolved}")
        };
    }
    let mut n = path_normalize(&resolved);
    if !n.starts_with('/') {
        n = format!("/{n}");
    }
    if n.len() > 1 && n.ends_with('/') {
        n.truncate(n.len() - 1);
    }
    n
}

fn path_dirname(p: &str) -> String {
    if p.is_empty() {
        return ".".to_string();
    }
    let bytes = p.as_bytes();
    let mut end = p.len();
    while end > 1 && bytes[end - 1] == b'/' {
        end -= 1;
    }
    let s = &p[..end];
    match s.rfind('/') {
        None => ".".to_string(),
        Some(0) => "/".to_string(),
        Some(i) => s[..i].to_string(),
    }
}

fn path_basename(p: &str, ext: Option<&str>) -> String {
    let bytes = p.as_bytes();
    let mut end = p.len();
    while end > 1 && bytes[end - 1] == b'/' {
        end -= 1;
    }
    let s = &p[..end];
    let base = match s.rfind('/') {
        Some(i) => &s[i + 1..],
        None => s,
    };
    match ext {
        Some(e) if !e.is_empty() && base.ends_with(e) && base != e => {
            base[..base.len() - e.len()].to_string()
        }
        _ => base.to_string(),
    }
}

fn path_extname(p: &str) -> String {
    let base = path_basename(p, None);
    match base.rfind('.') {
        Some(0) | None => String::new(),
        Some(i) => base[i..].to_string(),
    }
}

fn path_relative(from: &str, to: &str) -> String {
    let f = path_resolve(&[from.to_string()]);
    let t = path_resolve(&[to.to_string()]);
    let fp: Vec<&str> = f.split('/').filter(|s| !s.is_empty()).collect();
    let tp: Vec<&str> = t.split('/').filter(|s| !s.is_empty()).collect();
    let mut i = 0;
    while i < fp.len() && i < tp.len() && fp[i] == tp[i] {
        i += 1;
    }
    let mut out: Vec<String> = Vec::new();
    for _ in i..fp.len() {
        out.push("..".to_string());
    }
    for seg in &tp[i..] {
        out.push((*seg).to_string());
    }
    out.join("/")
}

fn install_path(interp: &mut Interp) {
    let path = new_ns(interp);
    set_fn(interp, path, "join", 0, |cx, _t, args| {
        let mut parts = Vec::with_capacity(args.len());
        for &a in args {
            parts.push(cx.to_string(a)?);
        }
        Ok(cx.string(&path_join(&parts)))
    });
    set_fn(interp, path, "resolve", 0, |cx, _t, args| {
        let mut parts = Vec::with_capacity(args.len());
        for &a in args {
            parts.push(cx.to_string(a)?);
        }
        Ok(cx.string(&path_resolve(&parts)))
    });
    set_fn(interp, path, "normalize", 1, |cx, _t, args| {
        let p = str_arg(cx, args, 0)?;
        Ok(cx.string(&path_normalize(&p)))
    });
    set_fn(interp, path, "dirname", 1, |cx, _t, args| {
        let p = str_arg(cx, args, 0)?;
        Ok(cx.string(&path_dirname(&p)))
    });
    set_fn(interp, path, "basename", 2, |cx, _t, args| {
        let p = str_arg(cx, args, 0)?;
        let ext = match args.get(1).copied().filter(|v| !v.is_undefined()) {
            Some(v) => Some(cx.to_string(v)?),
            None => None,
        };
        Ok(cx.string(&path_basename(&p, ext.as_deref())))
    });
    set_fn(interp, path, "extname", 1, |cx, _t, args| {
        let p = str_arg(cx, args, 0)?;
        Ok(cx.string(&path_extname(&p)))
    });
    set_fn(interp, path, "isAbsolute", 1, |cx, _t, args| {
        let p = str_arg(cx, args, 0)?;
        Ok(NanBox::boolean(p.starts_with('/')))
    });
    set_fn(interp, path, "relative", 2, |cx, _t, args| {
        let from = str_arg(cx, args, 0)?;
        let to = str_arg(cx, args, 1)?;
        Ok(cx.string(&path_relative(&from, &to)))
    });
    set_fn(interp, path, "parse", 1, |cx, _t, args| {
        let p = str_arg(cx, args, 0)?;
        let root = if p.starts_with('/') { "/" } else { "" };
        let dir = path_dirname(&p);
        let base = path_basename(&p, None);
        let ext = path_extname(&p);
        let name = base[..base.len() - ext.len()].to_string();
        let o = cx.new_object();
        let rv = cx.string(root);
        cx.set(o, "root", rv);
        let dv = cx.string(&dir);
        cx.set(o, "dir", dv);
        let bv = cx.string(&base);
        cx.set(o, "base", bv);
        let ev = cx.string(&ext);
        cx.set(o, "ext", ev);
        let nv = cx.string(&name);
        cx.set(o, "name", nv);
        Ok(o)
    });
    set_fn(interp, path, "format", 1, |cx, _t, args| {
        let o = arg(args, 0);
        let get = |cx: &mut Ctx<'_>, k: &str| -> Result<String, NanBox> {
            let v = cx.get(o, k)?;
            if v.is_undefined() || v.is_null() {
                Ok(String::new())
            } else {
                cx.to_string(v)
            }
        };
        let mut base = get(cx, "base")?;
        if base.is_empty() {
            base = format!("{}{}", get(cx, "name")?, get(cx, "ext")?);
        }
        let mut dir = get(cx, "dir")?;
        if dir.is_empty() {
            dir = get(cx, "root")?;
        }
        let out = if dir.is_empty() {
            base
        } else if dir.ends_with('/') {
            format!("{dir}{base}")
        } else {
            format!("{dir}/{base}")
        };
        Ok(cx.string(&out))
    });
    set_str(interp, path, "sep", "/");
    set_str(interp, path, "delimiter", ":");
    set_fn(interp, path, "matchesGlob", 2, |cx, _t, args| {
        matches_glob_fn(cx, args, false)
    });
    set_fn(interp, path, "toNamespacedPath", 1, |_cx, _t, args| {
        Ok(arg(args, 0))
    });
    let win = install_win32_path(interp);
    // `path` is the platform's flavour; each carries `posix` and `win32`.
    for ns in [path, win] {
        interp
            .realm_mut()
            .set_property(ns, "posix", NanBox::handle(path.to_raw()));
        interp
            .realm_mut()
            .set_property(ns, "win32", NanBox::handle(win.to_raw()));
    }
    declare(interp, "path", if cfg!(windows) { win } else { path });
}

/// `path.matchesGlob(path, pattern)`: both strings, else Node's type error.
fn matches_glob_fn(cx: &mut Ctx<'_>, args: &[NanBox], windows: bool) -> Result<NanBox, NanBox> {
    let mut parts = Vec::with_capacity(2);
    for (i, name) in ["path", "pattern"].iter().enumerate() {
        let v = arg(args, i);
        if cx.type_of(v) != "string" {
            let e = cx.type_error(&format!(
                "The \"{name}\" argument must be of type string. Received {}",
                cx.type_of(v)
            ));
            let code = cx.string("ERR_INVALID_ARG_TYPE");
            cx.set(e, "code", code);
            return Err(e);
        }
        parts.push(cx.to_string(v)?);
    }
    Ok(NanBox::boolean(glob_match(&parts[1], &parts[0], windows)))
}

/// Whether `path` matches the glob `pattern`: `*` and `?` within a path
/// segment, `**` across segments, `[...]` / `[!...]` classes and `{a,b}`
/// alternatives; on Windows either slash separates.
#[must_use]
pub fn glob_match(pattern: &str, path: &str, windows: bool) -> bool {
    let norm = |s: &str| -> Vec<char> {
        s.chars()
            .map(|c| if windows && c == '\\' { '/' } else { c })
            .collect()
    };
    expand_braces(pattern)
        .iter()
        .any(|p| glob_here(&norm(p), &norm(path)))
}

/// `{a,b}` alternatives, expanded (nested ones too).
fn expand_braces(pattern: &str) -> Vec<String> {
    let bytes: Vec<char> = pattern.chars().collect();
    let Some(open) = bytes.iter().position(|&c| c == '{') else {
        return vec![pattern.to_string()];
    };
    let mut depth = 0;
    let mut close = None;
    let mut commas = Vec::new();
    for (i, &c) in bytes.iter().enumerate().skip(open) {
        match c {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    close = Some(i);
                    break;
                }
            }
            ',' if depth == 1 => commas.push(i),
            _ => {}
        }
    }
    let Some(close) = close else {
        return vec![pattern.to_string()];
    };
    let head: String = bytes[..open].iter().collect();
    let tail: String = bytes[close + 1..].iter().collect();
    let mut bounds = vec![open];
    bounds.extend(&commas);
    bounds.push(close);
    let mut out = Vec::new();
    for w in bounds.windows(2) {
        let alt: String = bytes[w[0] + 1..w[1]].iter().collect();
        out.extend(expand_braces(&format!("{head}{alt}{tail}")));
    }
    out
}

fn glob_here(p: &[char], s: &[char]) -> bool {
    match p.first() {
        None => s.is_empty(),
        Some('*') if p.get(1) == Some(&'*') => {
            // `**`: any number of whole segments (with the `/` after it).
            let rest = if p.get(2) == Some(&'/') {
                &p[3..]
            } else {
                &p[2..]
            };
            if glob_here(rest, s) {
                return true;
            }
            (0..s.len()).any(|i| s[i] == '/' && glob_here(rest, &s[i + 1..]))
                || (rest.is_empty() && !s.is_empty())
        }
        Some('*') => (0..=s.len())
            .take_while(|&i| i == 0 || s[i - 1] != '/')
            .any(|i| glob_here(&p[1..], &s[i..])),
        Some('?') => s.first().is_some_and(|&c| c != '/') && glob_here(&p[1..], &s[1..]),
        Some('[') => {
            let Some(end) = p.iter().skip(2).position(|&c| c == ']').map(|i| i + 2) else {
                return s.first() == Some(&'[') && glob_here(&p[1..], &s[1..]);
            };
            let Some(&c) = s.first() else { return false };
            let (negate, set) = match p[1] {
                '!' | '^' => (true, &p[2..end]),
                _ => (false, &p[1..end]),
            };
            let mut hit = false;
            let mut i = 0;
            while i < set.len() {
                if i + 2 < set.len() && set[i + 1] == '-' {
                    hit |= set[i] <= c && c <= set[i + 2];
                    i += 3;
                } else {
                    hit |= set[i] == c;
                    i += 1;
                }
            }
            hit != negate && c != '/' && glob_here(&p[end + 1..], &s[1..])
        }
        Some(&c) => s.first() == Some(&c) && glob_here(&p[1..], &s[1..]),
    }
}

/// The working directory, for `path.win32.resolve`.
fn cwd_string() -> String {
    #[cfg(feature = "std")]
    {
        std::env::current_dir()
            .map(|p| super::winpath::strip_verbatim(&p.to_string_lossy()))
            .unwrap_or_else(|_| ".".to_string())
    }
    #[cfg(not(feature = "std"))]
    {
        "/".to_string()
    }
}

/// `path.win32`: Windows path semantics ([`super::winpath`]).
fn install_win32_path(interp: &mut Interp) -> Handle {
    use super::winpath as w;
    let path = new_ns(interp);
    set_fn(interp, path, "matchesGlob", 2, |cx, _t, args| {
        matches_glob_fn(cx, args, true)
    });
    fn strings(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<Vec<String>, NanBox> {
        args.iter().map(|&a| cx.to_string(a)).collect()
    }
    set_fn(interp, path, "join", 0, |cx, _t, args| {
        let parts = strings(cx, args)?;
        Ok(cx.string(&w::join(&parts)))
    });
    set_fn(interp, path, "resolve", 0, |cx, _t, args| {
        let parts = strings(cx, args)?;
        Ok(cx.string(&w::resolve(&parts, &cwd_string())))
    });
    set_fn(interp, path, "normalize", 1, |cx, _t, args| {
        let p = str_arg(cx, args, 0)?;
        Ok(cx.string(&w::normalize(&p)))
    });
    set_fn(interp, path, "dirname", 1, |cx, _t, args| {
        let p = str_arg(cx, args, 0)?;
        Ok(cx.string(&w::dirname(&p)))
    });
    set_fn(interp, path, "basename", 2, |cx, _t, args| {
        let p = str_arg(cx, args, 0)?;
        let ext = match args.get(1).copied().filter(|v| !v.is_undefined()) {
            Some(v) => Some(cx.to_string(v)?),
            None => None,
        };
        Ok(cx.string(&w::basename(&p, ext.as_deref())))
    });
    set_fn(interp, path, "extname", 1, |cx, _t, args| {
        let p = str_arg(cx, args, 0)?;
        Ok(cx.string(&w::extname(&p)))
    });
    set_fn(interp, path, "isAbsolute", 1, |cx, _t, args| {
        let p = str_arg(cx, args, 0)?;
        Ok(NanBox::boolean(w::is_absolute(&p)))
    });
    set_fn(interp, path, "relative", 2, |cx, _t, args| {
        let from = str_arg(cx, args, 0)?;
        let to = str_arg(cx, args, 1)?;
        Ok(cx.string(&w::relative(&from, &to, &cwd_string())))
    });
    set_fn(interp, path, "toNamespacedPath", 1, |cx, _t, args| {
        let v = arg(args, 0);
        if cx.type_of(v) != "string" {
            return Ok(v);
        }
        let p = cx.to_string(v)?;
        Ok(cx.string(&w::to_namespaced(&p, &cwd_string())))
    });
    set_fn(interp, path, "parse", 1, |cx, _t, args| {
        let p = str_arg(cx, args, 0)?;
        let (root, dir, base, ext, name) = w::parse(&p);
        let o = cx.new_object();
        for (k, v) in [
            ("root", root),
            ("dir", dir),
            ("base", base),
            ("ext", ext),
            ("name", name),
        ] {
            let sv = cx.string(&v);
            cx.set(o, k, sv);
        }
        Ok(o)
    });
    set_fn(interp, path, "format", 1, |cx, _t, args| {
        let o = arg(args, 0);
        let get = |cx: &mut Ctx<'_>, k: &str| -> Result<String, NanBox> {
            let v = cx.get(o, k)?;
            if v.is_undefined() || v.is_null() {
                Ok(String::new())
            } else {
                cx.to_string(v)
            }
        };
        let mut base = get(cx, "base")?;
        if base.is_empty() {
            base = format!("{}{}", get(cx, "name")?, get(cx, "ext")?);
        }
        let mut dir = get(cx, "dir")?;
        let root = get(cx, "root")?;
        if dir.is_empty() {
            dir = root.clone();
        }
        let out = if dir.is_empty() {
            base
        } else if dir == root || dir.ends_with(['\\', '/']) {
            format!("{dir}{base}")
        } else {
            format!("{dir}\\{base}")
        };
        Ok(cx.string(&out))
    });
    set_str(interp, path, "sep", "\\");
    set_str(interp, path, "delimiter", ";");
    path
}

// ===========================================================================
// os
// ===========================================================================

fn os_platform() -> &'static str {
    #[cfg(feature = "std")]
    {
        match std::env::consts::OS {
            "macos" => "darwin",
            "windows" => "win32",
            other => match other {
                "linux" => "linux",
                "freebsd" => "freebsd",
                "openbsd" => "openbsd",
                "android" => "android",
                _ => "linux",
            },
        }
    }
    #[cfg(not(feature = "std"))]
    {
        "linux"
    }
}

fn os_arch() -> &'static str {
    #[cfg(feature = "std")]
    {
        match std::env::consts::ARCH {
            "x86_64" => "x64",
            "x86" => "ia32",
            "aarch64" => "arm64",
            "arm" => "arm",
            other => other,
        }
    }
    #[cfg(not(feature = "std"))]
    {
        "x64"
    }
}

fn os_type() -> &'static str {
    match os_platform() {
        "darwin" => "Darwin",
        "win32" => "Windows_NT",
        _ => "Linux",
    }
}

fn env_var(_name: &str) -> Option<String> {
    #[cfg(feature = "std")]
    {
        std::env::var(_name).ok()
    }
    #[cfg(not(feature = "std"))]
    {
        None
    }
}

fn install_os(interp: &mut Interp) {
    let os = new_ns(interp);
    set_fn(interp, os, "platform", 0, |cx, _t, _a| {
        Ok(cx.string(os_platform()))
    });
    set_fn(interp, os, "arch", 0, |cx, _t, _a| Ok(cx.string(os_arch())));
    set_fn(interp, os, "type", 0, |cx, _t, _a| Ok(cx.string(os_type())));
    set_fn(
        interp,
        os,
        "release",
        0,
        |cx, _t, _a| Ok(cx.string("0.0.0")),
    );
    set_fn(interp, os, "version", 0, |cx, _t, _a| {
        Ok(cx.string("kataan"))
    });
    set_fn(interp, os, "homedir", 0, |cx, _t, _a| {
        let h = env_var("HOME")
            .or_else(|| env_var("USERPROFILE"))
            .unwrap_or_else(|| "/".to_string());
        Ok(cx.string(&h))
    });
    set_fn(interp, os, "tmpdir", 0, |cx, _t, _a| {
        let t = env_var("TMPDIR")
            .or_else(|| env_var("TMP"))
            .or_else(|| env_var("TEMP"))
            .unwrap_or_else(|| "/tmp".to_string());
        Ok(cx.string(&t))
    });
    set_fn(interp, os, "hostname", 0, |cx, _t, _a| {
        let h = env_var("HOSTNAME")
            .or_else(|| env_var("COMPUTERNAME"))
            .unwrap_or_else(|| "localhost".to_string());
        Ok(cx.string(&h))
    });
    set_fn(interp, os, "endianness", 0, |cx, _t, _a| {
        Ok(cx.string(if cfg!(target_endian = "big") {
            "BE"
        } else {
            "LE"
        }))
    });
    set_fn(interp, os, "totalmem", 0, |_cx, _t, _a| {
        Ok(NanBox::number(8.0 * 1024.0 * 1024.0 * 1024.0))
    });
    set_fn(interp, os, "freemem", 0, |_cx, _t, _a| {
        Ok(NanBox::number(4.0 * 1024.0 * 1024.0 * 1024.0))
    });
    set_fn(interp, os, "uptime", 0, |_cx, _t, _a| {
        Ok(NanBox::number(0.0))
    });
    set_fn(interp, os, "loadavg", 0, |cx, _t, _a| {
        Ok(cx.new_array(vec![
            NanBox::number(0.0),
            NanBox::number(0.0),
            NanBox::number(0.0),
        ]))
    });
    set_fn(interp, os, "cpus", 0, |cx, _t, _a| {
        let n = cpu_count();
        let mut arr = Vec::with_capacity(n);
        for _ in 0..n {
            let o = cx.new_object();
            let model = cx.string("kataan virtual CPU");
            cx.set(o, "model", model);
            cx.set(o, "speed", NanBox::number(2400.0));
            let times = cx.new_object();
            for k in ["user", "nice", "sys", "idle", "irq"] {
                cx.set(times, k, NanBox::number(0.0));
            }
            cx.set(o, "times", times);
            arr.push(o);
        }
        Ok(cx.new_array(arr))
    });
    let eol = if cfg!(target_os = "windows") {
        "\r\n"
    } else {
        "\n"
    };
    set_str(interp, os, "EOL", eol);
    install_os_constants(interp, os);
    declare(interp, "os", os);
}

/// `os.constants`: this platform's tables (`super::osconst`).
fn install_os_constants(interp: &mut Interp, os: Handle) {
    use super::osconst;
    let table = |interp: &mut Interp, rows: &[(&str, i32)]| {
        let o = new_ns(interp);
        for &(k, v) in rows {
            set_num(interp, o, k, f64::from(v));
        }
        NanBox::handle(o.to_raw())
    };
    let c = new_ns(interp);
    set_num(interp, c, "UV_UDP_REUSEADDR", 4.0);
    let dlopen = table(interp, osconst::DLOPEN);
    interp.realm_mut().set_property(c, "dlopen", dlopen);
    let errno = table(interp, &osconst::errno());
    interp.realm_mut().set_property(c, "errno", errno);
    let signals = table(interp, &osconst::signals());
    interp.realm_mut().set_property(c, "signals", signals);
    let priority = table(interp, osconst::PRIORITY);
    interp.realm_mut().set_property(c, "priority", priority);
    interp
        .realm_mut()
        .set_property(os, "constants", NanBox::handle(c.to_raw()));
}

fn cpu_count() -> usize {
    #[cfg(feature = "std")]
    {
        std::thread::available_parallelism()
            .map(core::num::NonZeroUsize::get)
            .unwrap_or(1)
    }
    #[cfg(not(feature = "std"))]
    {
        1
    }
}

// ===========================================================================
// util
// ===========================================================================

fn install_util(interp: &mut Interp) {
    let util = new_ns(interp);
    // `inspect` / `format` / `formatWithOptions` /
    // `stripVTControlCharacters`, loaded on first use (`super::inspect`).
    super::inspect::install_util(interp, util);
    set_fn(interp, util, "inherits", 2, |cx, _t, args| {
        // Re-link the existing `ctor.prototype` under `superCtor.prototype`
        // (modern Node semantics — preserves the prototype object `new` uses).
        let ctor = arg(args, 0);
        let super_ctor = arg(args, 1);
        let g = cx.global();
        let obj = cx.get(g, "Object")?;
        let set_proto = cx.get(obj, "setPrototypeOf")?;
        let ctor_proto = cx.get(ctor, "prototype")?;
        let super_proto = cx.get(super_ctor, "prototype")?;
        cx.set(ctor, "super_", super_ctor);
        let u = cx.undefined();
        cx.call(set_proto, u, &[ctor_proto, super_proto])?;
        Ok(NanBox::undefined())
    });
    set_fn(interp, util, "deprecate", 3, |_cx, _t, args| {
        // Divergence: returns the original function unwrapped (no one-shot warning),
        // since a per-call wrapper cannot be minted from a host closure.
        Ok(arg(args, 0))
    });
    // `util.promisify` — see the generic invoker/callback pair below.
    install_promisify(interp, util);
    // `util.types.*`.
    let types = new_ns(interp);
    // By internal slot (`Interp::inspect_kind`), not by prototype or
    // `Symbol.toStringTag`.
    const KINDS: [(&str, &[&str]); 30] = [
        ("isDate", &["Date"]),
        ("isRegExp", &["RegExp"]),
        ("isMap", &["Map"]),
        ("isSet", &["Set"]),
        ("isWeakMap", &["WeakMap"]),
        ("isWeakSet", &["WeakSet"]),
        ("isPromise", &["Promise"]),
        ("isArrayBuffer", &["ArrayBuffer"]),
        ("isSharedArrayBuffer", &["SharedArrayBuffer"]),
        ("isAnyArrayBuffer", &["ArrayBuffer", "SharedArrayBuffer"]),
        ("isProxy", &["Proxy"]),
        ("isNativeError", &["Error"]),
        ("isDataView", &["DataView"]),
        ("isArgumentsObject", &["Arguments"]),
        ("isMapIterator", &["Map Iterator"]),
        ("isSetIterator", &["Set Iterator"]),
        ("isNumberObject", &["Number"]),
        ("isStringObject", &["String"]),
        ("isBooleanObject", &["Boolean"]),
        ("isBigIntObject", &["BigInt"]),
        ("isSymbolObject", &["Symbol"]),
        (
            "isBoxedPrimitive",
            &["Number", "String", "Boolean", "BigInt", "Symbol"],
        ),
        ("isUint8Array", &["Uint8Array"]),
        ("isUint8ClampedArray", &["Uint8ClampedArray"]),
        ("isUint16Array", &["Uint16Array"]),
        ("isUint32Array", &["Uint32Array"]),
        ("isInt8Array", &["Int8Array"]),
        ("isInt16Array", &["Int16Array"]),
        ("isInt32Array", &["Int32Array"]),
        ("isFloat64Array", &["Float64Array"]),
    ];
    for (name, kinds) in KINDS {
        // (Node's checks are V8 builtins of length 0; its typed-array ones,
        // JS functions of one parameter.)
        let length = u32::from(name.ends_with("Array"));
        set_fn(interp, types, name, length, move |cx, _t, args| {
            let k = cx.interp_mut().inspect_kind(arg(args, 0));
            Ok(NanBox::boolean(k.is_some_and(|k| kinds.contains(&k))))
        });
    }
    for (name, kinds) in [
        ("isFloat32Array", &["Float32Array"][..]),
        ("isBigInt64Array", &["BigInt64Array"][..]),
        ("isBigUint64Array", &["BigUint64Array"][..]),
    ] {
        set_fn(interp, types, name, 1, move |cx, _t, args| {
            let k = cx.interp_mut().inspect_kind(arg(args, 0));
            Ok(NanBox::boolean(k.is_some_and(|k| kinds.contains(&k))))
        });
    }
    set_fn(interp, types, "isTypedArray", 1, |cx, _t, args| {
        let k = cx.interp_mut().inspect_kind(arg(args, 0));
        Ok(NanBox::boolean(k.is_some_and(|k| {
            k.len() > 5 && k.ends_with("Array") && k != "Array"
        })))
    });
    set_fn(interp, types, "isArrayBufferView", 1, |cx, _t, args| {
        let k = cx.interp_mut().inspect_kind(arg(args, 0));
        Ok(NanBox::boolean(k.is_some_and(|k| {
            k == "DataView" || (k.len() > 5 && k.ends_with("Array") && k != "Array")
        })))
    });
    set_fn(interp, types, "isAsyncFunction", 0, |cx, _t, args| {
        Ok(NanBox::boolean(
            cx.interp_mut().function_flavour(arg(args, 0)).0,
        ))
    });
    set_fn(interp, types, "isGeneratorFunction", 0, |cx, _t, args| {
        Ok(NanBox::boolean(
            cx.interp_mut().function_flavour(arg(args, 0)).1,
        ))
    });
    set_fn(interp, types, "isGeneratorObject", 0, |cx, _t, args| {
        Ok(NanBox::boolean(
            cx.interp_mut().is_generator_object(arg(args, 0)),
        ))
    });
    set_fn(
        interp,
        types,
        "isModuleNamespaceObject",
        0,
        |cx, _t, args| {
            Ok(NanBox::boolean(
                cx.interp_mut().is_module_namespace(arg(args, 0)),
            ))
        },
    );
    // No value is a V8 `External` here (no native addons).
    set_fn(interp, types, "isExternal", 0, |_cx, _t, _args| {
        Ok(NanBox::boolean(false))
    });
    // (`isKeyObject` / `isCryptoKey` are JS, over `node:crypto` and the
    // `CryptoKey` global: `src/host/cjs.rs`'s prelude.)
    interp
        .realm_mut()
        .set_property(util, "types", NanBox::handle(types.to_raw()));
    declare(interp, "util", util);
}

/// Install `util.promisify` plus its shared, pre-registered invoker + callback.
///
/// `promisify(fn)` returns `invoker.bind(undefined, fn)`. Calling that runs
/// `invoker(fn, ...args)`, which builds a deferred promise, binds the token into
/// the generic Node-style callback, calls `fn(...args, callback)`, and hands the
/// promise back. The callback settles the deferred from the pinned
/// `[resolve, reject]` pair.
fn install_promisify(interp: &mut Interp, util: Handle) {
    // The generic `(token, err, value)` callback, stashed as a hidden util slot.
    let cb = interp.register_fn("nodeUtilPromisifyCallback", 3, |cx, _t, args| {
        let token = cx.to_number(arg(args, 0))? as u32;
        let pair = cx.persistent(token);
        let resolve = cx.array_get(pair, 0);
        let reject = cx.array_get(pair, 1);
        let err = arg(args, 1);
        let u = cx.undefined();
        if err.is_null() || err.is_undefined() {
            cx.call(resolve, u, &[arg(args, 2)])?;
        } else {
            cx.call(reject, u, &[err])?;
        }
        cx.release_persistent(token);
        Ok(NanBox::undefined())
    });
    interp
        .realm_mut()
        .set_hidden_property(util, "\u{0}promisifyCb", cb);
    // (Held here too: the CLI drops the `util` global.)
    let cb_idx = interp.persist(cb);

    // The generic invoker: `(fn, ...args)` → Promise.
    let invoker = interp.register_fn("nodeUtilPromisifyInvoker", 1, move |cx, _t, args| {
        let fn_v = arg(args, 0);
        let real = &args[1..];
        let (promise, token) = cx.deferred()?;
        // Bind the token into the shared callback.
        let cb = cx.persistent(cb_idx);
        let bind = cx.get(cb, "bind")?;
        let u = cx.undefined();
        let bound = cx.call(bind, cb, &[u, NanBox::number(f64::from(token))])?;
        let mut call_args = real.to_vec();
        call_args.push(bound);
        // If `fn` throws synchronously, reject the promise.
        if let Err(e) = cx.call(fn_v, u, &call_args) {
            let pair = cx.persistent(token);
            let reject = cx.array_get(pair, 1);
            let _ = cx.call(reject, u, &[e]);
            cx.release_persistent(token);
        }
        Ok(promise)
    });
    let invoker_idx = interp.persist(invoker);
    interp
        .realm_mut()
        .set_hidden_property(util, "\u{0}promisifyInvoker", invoker);

    set_fn(interp, util, "promisify", 1, move |cx, _t, args| {
        let fn_v = arg(args, 0);
        if !cx.is_callable(fn_v) {
            return Err(cx.type_error("The \"original\" argument must be of type function"));
        }
        let invoker = cx.persistent(invoker_idx);
        let bind = cx.get(invoker, "bind")?;
        let u = cx.undefined();
        cx.call(bind, invoker, &[u, fn_v])
    });
}

// ===========================================================================
// querystring
// ===========================================================================

fn qs_escape(s: &str) -> String {
    let mut out = String::new();
    for &b in s.as_bytes() {
        if b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')'
            )
        {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn qs_unescape(s: &str) -> String {
    String::from_utf8_lossy(&qs_unescape_bytes(s, false)).into_owned()
}

/// `querystring.unescapeBuffer`: the bytes `s`'s `%XX` escapes stand for
/// (and `+` as a space, with `decode_spaces`).
fn qs_unescape_bytes(s: &str, decode_spaces: bool) -> Vec<u8> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let (Some(h), Some(l)) = (hexval(b[i + 1]), hexval(b[i + 2]))
        {
            out.push((h << 4) | l);
            i += 3;
            continue;
        }
        out.push(if decode_spaces && b[i] == b'+' {
            b' '
        } else {
            b[i]
        });
        i += 1;
    }
    out
}

fn install_querystring(interp: &mut Interp) {
    let qs = new_ns(interp);
    set_fn(interp, qs, "escape", 1, |cx, _t, args| {
        let s = str_arg(cx, args, 0)?;
        Ok(cx.string(&qs_escape(&s)))
    });
    set_fn(interp, qs, "unescape", 2, |cx, _t, args| {
        let s = str_arg(cx, args, 0)?;
        let spaces = cx.to_boolean(arg(args, 1));
        let bytes = qs_unescape_bytes(&s, spaces);
        Ok(cx.string(&String::from_utf8_lossy(&bytes)))
    });
    set_fn(interp, qs, "unescapeBuffer", 2, |cx, _t, args| {
        let s = str_arg(cx, args, 0)?;
        let spaces = cx.to_boolean(arg(args, 1));
        super::buffer::make_buffer(cx, qs_unescape_bytes(&s, spaces))
    });
    // (Lengths as Node's `(qs, sep, eq, options)` / `(obj, sep, eq, options)`.)
    set_fn(interp, qs, "parse", 4, |cx, _t, args| {
        let s = str_arg(cx, args, 0)?;
        let sep = opt_sep(cx, args, 1, "&")?;
        let eq = opt_sep(cx, args, 2, "=")?;
        let out = cx.new_object();
        if !s.is_empty() {
            for pair in s.split(sep.as_str()) {
                if pair.is_empty() {
                    continue;
                }
                let (k, v) = match pair.split_once(eq.as_str()) {
                    Some((k, v)) => (k, v),
                    None => (pair, ""),
                };
                let key = qs_unescape(&k.replace('+', " "));
                let val = qs_unescape(&v.replace('+', " "));
                let val_box = cx.string(&val);
                // Repeated keys accumulate into an array.
                if cx.has_own(out, &key) {
                    let existing = cx.get(out, &key)?;
                    if cx.is_array(existing) {
                        let n = cx.array_len(existing).unwrap_or(0);
                        cx.array_set(existing, n, val_box);
                    } else {
                        let arr = cx.new_array(vec![existing, val_box]);
                        cx.set(out, &key, arr);
                    }
                } else {
                    cx.set(out, &key, val_box);
                }
            }
        }
        Ok(out)
    });
    set_fn(interp, qs, "stringify", 4, |cx, _t, args| {
        let obj = arg(args, 0);
        let sep = opt_sep(cx, args, 1, "&")?;
        let eq = opt_sep(cx, args, 2, "=")?;
        if !cx.is_object(obj) {
            return Ok(cx.string(""));
        }
        let mut parts: Vec<String> = Vec::new();
        for key in cx.own_keys(obj) {
            let ek = qs_escape(&key);
            let v = cx.get(obj, &key)?;
            if cx.is_array(v) {
                let n = cx.array_len(v).unwrap_or(0);
                for i in 0..n {
                    let e = cx.array_get(v, i);
                    let ev = qs_escape(&cx.to_string(e)?);
                    parts.push(format!("{ek}{eq}{ev}"));
                }
            } else {
                let sv = if v.is_undefined() || v.is_null() {
                    String::new()
                } else {
                    qs_escape(&cx.to_string(v)?)
                };
                parts.push(format!("{ek}{eq}{sv}"));
            }
        }
        Ok(cx.string(&parts.join(sep.as_str())))
    });
    // `querystring.decode`/`encode` aliases.
    if let Some(parse) = interp.realm().get_property(qs, "parse") {
        interp.realm_mut().set_property(qs, "decode", parse);
    }
    if let Some(stringify) = interp.realm().get_property(qs, "stringify") {
        interp.realm_mut().set_property(qs, "encode", stringify);
    }
    declare(interp, "querystring", qs);
}

fn opt_sep(cx: &mut Ctx<'_>, args: &[NanBox], i: usize, default: &str) -> Result<String, NanBox> {
    match args
        .get(i)
        .copied()
        .filter(|v| !v.is_undefined() && !v.is_null())
    {
        Some(v) => cx.to_string(v),
        None => Ok(default.to_string()),
    }
}

// ===========================================================================
// process (additive: fetch-or-create the global)
// ===========================================================================

/// The Node release whose API `process.version` reports Kataan as
/// implementing.
pub const NODE_VERSION: &str = "v22.13.1";

fn install_process(interp: &mut Interp) {
    let g = interp.global_object().expect("global");
    // Fetch-or-create — the timers agent also augments `process` (nextTick), so we
    // never overwrite an existing object.
    let proc = match interp
        .realm()
        .get_property(g, "process")
        .and_then(|v| v.as_handle().map(Handle::from_raw))
    {
        Some(h) => h,
        None => {
            let h = interp.realm_mut().new_object();
            declare(interp, "process", h);
            h
        }
    };
    set_str(interp, proc, "platform", os_platform());
    set_str(interp, proc, "arch", os_arch());
    set_str(interp, proc, "version", NODE_VERSION);
    set_num(interp, proc, "pid", f64::from(std::process::id()));
    // (No portable parent-process query on Windows.)
    #[cfg(unix)]
    let ppid = std::os::unix::process::parent_id();
    #[cfg(not(unix))]
    let ppid = 0u32;
    set_num(interp, proc, "ppid", f64::from(ppid));

    // `process.versions`.
    let versions = interp.realm_mut().new_object();
    set_str(interp, versions, "node", &NODE_VERSION[1..]);
    set_str(interp, versions, "kataan", env!("CARGO_PKG_VERSION"));
    interp
        .realm_mut()
        .set_property(proc, "versions", NanBox::handle(versions.to_raw()));
    // As in Node, these are read-only (and enumerable).
    for key in ["platform", "arch", "version", "pid", "versions"] {
        interp.realm_mut().set_readonly_property(proc, key);
    }

    // `process.argv` — ["node", ...].
    let argv = interp.realm_mut().new_array(vec![]);
    let node = str_val(interp, "node");
    interp.realm_mut().set_element(argv, 0, node);
    interp
        .realm_mut()
        .set_property(proc, "argv", NanBox::handle(argv.to_raw()));

    // `process.env` — a snapshot object.
    let env = interp.realm_mut().new_object();
    #[cfg(feature = "std")]
    {
        for (k, v) in std::env::vars() {
            let vv = str_val(interp, &v);
            interp.realm_mut().set_property(env, &k, vv);
        }
    }
    interp
        .realm_mut()
        .set_property(proc, "env", NanBox::handle(env.to_raw()));

    set_fn(interp, proc, "cwd", 0, |cx, _t, _a| Ok(cx.string(&cwd())));
    // (A non-enumerable global, as in Node.)
    interp.realm_mut().mark_hidden(g, "process");
}

/// Sets `process.argv` to `args` (Node's shape: the runtime, then the script
/// path, then the script's own arguments).
pub fn set_argv(interp: &mut Interp, args: &[&str]) {
    let g = interp.global_object().expect("global");
    let Some(proc) = interp
        .realm()
        .get_property(g, "process")
        .and_then(|v| v.as_handle().map(Handle::from_raw))
    else {
        return;
    };
    let argv = interp.realm_mut().new_array(vec![]);
    for (i, a) in args.iter().enumerate() {
        let v = str_val(interp, a);
        interp.realm_mut().set_element(argv, i, v);
    }
    interp
        .realm_mut()
        .set_property(proc, "argv", NanBox::handle(argv.to_raw()));
}

// ===========================================================================
// require('node:...') shim
// ===========================================================================

fn install_require(interp: &mut Interp) {
    // Only add a `require` if none exists (a real CJS loader would own it).
    let g = interp.global_object().expect("global");
    if interp
        .realm()
        .get_property(g, "require")
        .is_some_and(|v| !v.is_undefined())
    {
        return;
    }
    interp.register_global_fn("require", 1, |cx, _t, args| {
        let spec = str_arg(cx, args, 0)?;
        let name = spec.strip_prefix("node:").unwrap_or(&spec);
        let g = cx.global();
        match name {
            "path" | "os" | "util" | "querystring" | "process" => cx.get(g, name),
            "buffer" => {
                // `require('buffer')` → `Buffer` plus `node:buffer`'s extras.
                let m = cx.new_object();
                let b = cx.get(g, "Buffer")?;
                cx.set(m, "Buffer", b);
                if let Some(x) = cx.hidden_get(g, super::buffer::MODULE_KEY) {
                    for k in cx.own_keys(x) {
                        let v = cx.get(x, &k)?;
                        cx.set(m, &k, v);
                    }
                }
                Ok(m)
            }
            other => Err(cx.error(&format!("Cannot find module '{other}'"))),
        }
    });
}

/// `path.resolve(base, rel)` — `rel` joined onto the absolute `base` and
/// normalised.
#[must_use]
pub fn path_resolve_from(base: &str, rel: &str) -> String {
    path_resolve(&[base.to_string(), rel.to_string()])
}
