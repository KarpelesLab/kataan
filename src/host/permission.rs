//! Node's permission model (ROADMAP §4.6): `--permission` and the
//! `--allow-*` flags, as Node 22.13 applies them.
//!
//! With `--permission` (Node 22 also spells it `--experimental-permission`),
//! the host refuses what the flags do not grant: file-system reads and
//! writes outside the `--allow-fs-read` / `--allow-fs-write` paths, child
//! processes (`--allow-child-process`), worker threads (`--allow-worker`),
//! WASI instances (`--allow-wasi`), native addons (`--allow-addons`) and
//! `process.binding`. A refusal is Node's `ERR_ACCESS_DENIED`
//! error: the message "Access to this API has been restricted", with the
//! `permission` asked for (`FileSystemRead`, `ChildProcess`, ...) and the
//! `resource` (the path as the program gave it, or `''`).
//!
//! Every decision is made here; the entry points (`node:fs`'s primitives,
//! `child_process`, `worker_threads`, `wasi`, the module loader and the
//! CLI's entry file) call in. The model is process-wide, so workers share
//! it, and the CLI sets it once before any JavaScript runs ([`Flags`]).
//! Whether it is on is one atomic load ([`enabled`]): a run without
//! `--permission` pays nothing else.
//!
//! # Paths
//!
//! A grant is `*` (every path), or a path resolved against the working
//! directory and normalized lexically (`.`, `..`, repeated and trailing
//! separators). A path with a `*` grants every path that starts with what
//! precedes the `*` (Node ignores the rest); an existing directory grants
//! itself and everything under it; anything else grants that path alone.
//! A checked path is resolved the same way and never through symbolic
//! links, so a link inside a granted directory reaches its target (Node's
//! documented limitation).
//!
//! Node 22 has no network permission, and neither does this.

use crate::heap::Handle;
use crate::nanbox::NanBox;
use crate::nbexec::{Ctx, Interp};
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use std::sync::OnceLock;

/// The model, set when `--permission` was given.
static MODEL: OnceLock<Model> = OnceLock::new();

/// The permission flags of the command line, as given
/// (`process.execArgv`); set when there were any.
static ARGV: OnceLock<Vec<String>> = OnceLock::new();

/// Node's message for a refused operation.
const RESTRICTED: &str = "Access to this API has been restricted";

/// Whether the permission model is on (`--permission`): the cheap test each
/// entry point makes before anything else.
#[inline]
#[must_use]
pub fn enabled() -> bool {
    MODEL.get().is_some()
}

/// What an operation does with a path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    /// Reads it (or its metadata, or a directory's entries).
    Read,
    /// Creates, changes or removes it.
    Write,
}

/// A permission that is not about paths.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    /// Spawning a child process (`--allow-child-process`).
    ChildProcess,
    /// Starting a worker thread (`--allow-worker`).
    WorkerThreads,
    /// Creating a WASI instance (`--allow-wasi`).
    Wasi,
}

impl Scope {
    /// The `permission` field Node reports for it.
    fn name(self) -> &'static str {
        match self {
            Scope::ChildProcess => "ChildProcess",
            Scope::WorkerThreads => "WorkerThreads",
            Scope::Wasi => "WASI",
        }
    }
}

/// A refused operation: what Node's `ERR_ACCESS_DENIED` error carries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Denied {
    message: &'static str,
    permission: &'static str,
    resource: String,
}

impl Denied {
    fn fs(access: Access, resource: &str) -> Self {
        Denied {
            message: RESTRICTED,
            permission: match access {
                Access::Read => "FileSystemRead",
                Access::Write => "FileSystemWrite",
            },
            resource: resource.to_string(),
        }
    }

    fn scope(scope: Scope) -> Self {
        Denied {
            message: RESTRICTED,
            permission: scope.name(),
            resource: String::new(),
        }
    }

    /// A refusal that names no permission (Node's `''`): `message` says
    /// what was refused.
    fn bare(message: &'static str) -> Self {
        Denied {
            message,
            permission: "",
            resource: String::new(),
        }
    }

    /// The JavaScript error: an `Error` with Node's message and its `code`,
    /// `permission` and `resource`.
    pub fn to_js(&self, cx: &mut Ctx<'_>) -> NanBox {
        let e = cx.error(self.message);
        let code = cx.string("ERR_ACCESS_DENIED");
        cx.set(e, "code", code);
        let permission = cx.string(self.permission);
        cx.set(e, "permission", permission);
        let resource = cx.string(&self.resource);
        cx.set(e, "resource", resource);
        e
    }
}

/// The first of `checks` the model refuses: `None` when it allows them
/// all, or is off.
#[inline]
#[must_use]
pub fn fs_refusal(checks: &[(Access, &str)]) -> Option<Denied> {
    MODEL.get()?.fs_refusal(checks)
}

/// [`fs_refusal`] of `checks`, as the JavaScript error to throw.
///
/// # Errors
/// `ERR_ACCESS_DENIED` for the first refused check.
#[inline]
pub fn check_fs(cx: &mut Ctx<'_>, checks: &[(Access, &str)]) -> Result<(), NanBox> {
    match fs_refusal(checks) {
        Some(d) => Err(d.to_js(cx)),
        None => Ok(()),
    }
}

/// `ERR_ACCESS_DENIED` when the model is on and does not grant `scope`.
///
/// # Errors
/// That error, as the JavaScript value to throw.
#[inline]
pub fn check(cx: &mut Ctx<'_>, scope: Scope) -> Result<(), NanBox> {
    match MODEL.get() {
        Some(m) if !m.grants(scope) => Err(Denied::scope(scope).to_js(cx)),
        _ => Ok(()),
    }
}

/// The refusal of a symbolic link to `target`: with the model on, Node
/// refuses any relative target outright (it could reach outside the
/// grants).
#[must_use]
pub fn symlink_target_refusal(target: &str) -> Option<Denied> {
    MODEL.get()?;
    (!is_absolute(target)).then(|| Denied::bare("relative symbolic link target"))
}

/// The module loader's read of the module file `path`: `Err` with Node's
/// message when the model refuses it. (The loader's errors are text, so an
/// ES module refused carries no `code`.)
///
/// # Errors
/// The refusal's message.
#[inline]
pub fn module_read(path: &str) -> Result<(), String> {
    match fs_refusal(&[(Access::Read, path)]) {
        Some(d) => Err(String::from(d.message)),
        None => Ok(()),
    }
}

/// The CLI's entry file `path` (resolved, as the loader reads it), when the
/// model refuses to read it: Node's report of the uncaught error (but the
/// version line), for stderr.
#[must_use]
pub fn entry_refusal(path: &str) -> Option<String> {
    let d = fs_refusal(&[(Access::Read, path)])?;
    Some(alloc::format!(
        "Error: {}\n    at node:internal/main/run_main_module {{\n  code: 'ERR_ACCESS_DENIED',\n  permission: '{}',\n  resource: '{}'\n}}\n",
        d.message,
        d.permission,
        d.resource.replace('\\', "\\\\").replace('\'', "\\'"),
    ))
}

/// The model's grants (see the module docs).
struct Model {
    read: Grant,
    write: Grant,
    child: bool,
    worker: bool,
    wasi: bool,
    addons: bool,
    /// The start-up warnings, `(type, message)`, in Node's order.
    warnings: Vec<(&'static str, String)>,
}

impl Model {
    fn grant(&self, access: Access) -> &Grant {
        match access {
            Access::Read => &self.read,
            Access::Write => &self.write,
        }
    }

    fn grants(&self, scope: Scope) -> bool {
        match scope {
            Scope::ChildProcess => self.child,
            Scope::WorkerThreads => self.worker,
            Scope::Wasi => self.wasi,
        }
    }

    fn fs_refusal(&self, checks: &[(Access, &str)]) -> Option<Denied> {
        let mut cwd = None;
        checks.iter().find_map(|&(access, path)| {
            let g = self.grant(access);
            (!g.all && !g.allows(&absolute(path, &mut cwd))).then(|| Denied::fs(access, path))
        })
    }

    /// `process.permission.has(scope[, reference])`.
    fn has(&self, scope: &str, reference: Option<&str>) -> bool {
        let fs = |g: &Grant| match reference {
            // (Node's `has('fs.read')`: every path, not some.)
            None => g.covers_everything(),
            Some(r) => g.all || g.allows(&absolute(r, &mut None)),
        };
        match scope {
            // (Node answers `fs` for every path only, whatever the reference.)
            "fs" => self.read.all && self.write.all,
            "fs.read" => fs(&self.read),
            "fs.write" => fs(&self.write),
            "child" => self.child,
            "worker" => self.worker,
            "wasi" => self.wasi,
            // (`inspector` has no flag; addons are not a scope `has` knows.)
            _ => false,
        }
    }
}

/// One access kind's grants.
#[derive(Default)]
struct Grant {
    /// `*`: every path.
    all: bool,
    rules: Vec<Rule>,
}

/// One granted path.
#[derive(Debug, PartialEq, Eq)]
enum Rule {
    /// This path alone.
    Exact(String),
    /// Every path starting with this text (a `*` pattern's head, or an
    /// existing directory with a trailing separator), and the directory
    /// itself when it ends with a separator.
    Under(String),
}

impl Grant {
    /// The grants of `--allow-fs-*` values `values`, relative paths taken
    /// from `cwd`.
    fn of(values: &[String], cwd: &str) -> Self {
        let mut g = Grant::default();
        for v in values {
            if v == "*" {
                g.all = true;
                continue;
            }
            let abs = resolve(v, cwd);
            g.rules.push(match abs.find('*') {
                Some(star) => Rule::Under(abs[..star].to_string()),
                None if std::path::Path::new(&abs).is_dir() => {
                    if abs.ends_with(SEP) {
                        Rule::Under(abs)
                    } else {
                        Rule::Under(alloc::format!("{abs}{SEP}"))
                    }
                }
                None => Rule::Exact(abs),
            });
        }
        g
    }

    /// Whether the resolved path `p` is granted.
    fn allows(&self, p: &str) -> bool {
        self.all
            || self.rules.iter().any(|r| match r {
                Rule::Exact(e) => e == p,
                Rule::Under(u) => p.starts_with(u.as_str()) || u.strip_suffix(SEP) == Some(p),
            })
    }

    /// Whether every path is granted (`*`, or the root directory).
    fn covers_everything(&self) -> bool {
        self.all
            || self
                .rules
                .iter()
                .any(|r| matches!(r, Rule::Under(u) if cfg!(not(windows)) && u == "/"))
    }
}

/// The path separator resolved paths use.
const SEP: char = if cfg!(windows) { '\\' } else { '/' };

/// The working directory (what relative paths are taken from).
fn cwd() -> String {
    std::env::current_dir()
        .map(|p| super::winpath::strip_verbatim(&p.to_string_lossy()))
        .unwrap_or_else(|_| String::from(if cfg!(windows) { "C:\\" } else { "/" }))
}

/// Whether `p` is an absolute path on this platform.
fn is_absolute(p: &str) -> bool {
    if cfg!(windows) {
        super::winpath::is_absolute(p)
    } else {
        p.starts_with('/')
    }
}

/// `p` resolved against the working directory (`cwd`, looked up once and
/// only for a relative path).
fn absolute(p: &str, cwd: &mut Option<String>) -> String {
    if is_absolute(p) {
        resolve(p, "")
    } else {
        resolve(p, cwd.get_or_insert_with(self::cwd))
    }
}

/// `path.resolve(cwd, p)` on this platform: absolute and lexically
/// normalized, with no trailing separator (but the root's).
fn resolve(p: &str, cwd: &str) -> String {
    if cfg!(windows) {
        super::winpath::resolve(&[p.to_string()], cwd)
    } else {
        super::node::path_resolve_from(cwd, p)
    }
}

/// The permission flags of a command line (and of `NODE_OPTIONS`), gathered
/// by the CLI and applied once, before the program runs ([`Flags::apply`]).
#[derive(Default)]
pub struct Flags {
    permission: bool,
    read: Vec<String>,
    write: Vec<String>,
    child: bool,
    worker: bool,
    wasi: bool,
    addons: bool,
    /// The flags as given on the command line (`process.execArgv`).
    argv: Vec<String>,
}

/// Why the permission flags cannot start the program.
#[derive(Debug, PartialEq, Eq)]
pub enum FlagError {
    /// `--allow-fs-read` / `--allow-fs-write` (spelled as given) without a
    /// path: Node's usage error, exit code 9.
    MissingValue(String),
    /// File-system grants without `--permission`: Node's
    /// `ERR_MISSING_OPTION`, exit code 1.
    MissingPermission,
}

impl FlagError {
    /// What to print on stderr, and the exit code. (An uncaught error's
    /// report, `MissingPermission`'s, wants the version line after it.)
    #[must_use]
    pub fn report(&self) -> (String, u8) {
        match self {
            FlagError::MissingValue(flag) => {
                (alloc::format!("kataan: {flag} requires an argument\n"), 9)
            }
            FlagError::MissingPermission => (
                String::from(
                    "TypeError [ERR_MISSING_OPTION]: --permission is required\n    at node:internal/process/pre_execution {\n  code: 'ERR_MISSING_OPTION'\n}\n",
                ),
                1,
            ),
        }
    }
}

impl Flags {
    /// Takes the permission flag at `args[i]` (with its value, when that is
    /// the next argument): how many arguments it took, 0 when `args[i]` is
    /// no permission flag.
    ///
    /// # Errors
    /// A file-system flag without its path.
    pub fn take(&mut self, args: &[String], i: usize) -> Result<usize, FlagError> {
        let next = args.get(i + 1).map(String::as_str);
        let n = self.parse(&args[i], next)?;
        self.argv.extend(args[i..i + n].iter().cloned());
        Ok(n)
    }

    /// Takes the permission flags among `NODE_OPTIONS`' words (which
    /// `process.execArgv` does not list).
    ///
    /// # Errors
    /// A file-system flag without its path.
    pub fn take_env(&mut self, options: &str) -> Result<(), FlagError> {
        let words: Vec<&str> = options.split_whitespace().collect();
        let mut i = 0;
        while let Some(w) = words.get(i) {
            i += self.parse(w, words.get(i + 1).copied())?.max(1);
        }
        Ok(())
    }

    fn parse(&mut self, a: &str, next: Option<&str>) -> Result<usize, FlagError> {
        match a {
            "--permission" | "--experimental-permission" => self.permission = true,
            "--no-permission" | "--no-experimental-permission" => self.permission = false,
            "--allow-child-process" => self.child = true,
            "--allow-worker" => self.worker = true,
            "--allow-wasi" => self.wasi = true,
            "--allow-addons" => self.addons = true,
            "--allow-fs-read" | "--allow-fs-write" => {
                let Some(v) = next.filter(|v| !v.is_empty() && !v.starts_with('-')) else {
                    return Err(FlagError::MissingValue(a.to_string()));
                };
                self.paths(a == "--allow-fs-read").push(v.to_string());
                return Ok(2);
            }
            _ => {
                let (read, v) = match (
                    a.strip_prefix("--allow-fs-read="),
                    a.strip_prefix("--allow-fs-write="),
                ) {
                    (Some(v), _) => (true, v),
                    (_, Some(v)) => (false, v),
                    _ => return Ok(0),
                };
                if v.is_empty() {
                    return Err(FlagError::MissingValue(a.to_string()));
                }
                self.paths(read).push(v.to_string());
            }
        }
        Ok(1)
    }

    fn paths(&mut self, read: bool) -> &mut Vec<String> {
        if read {
            &mut self.read
        } else {
            &mut self.write
        }
    }

    /// Sets the model up from the flags (once per process; a second call
    /// changes nothing). Without `--permission` nothing is checked, and
    /// `--allow-child-process` and the like are accepted but do nothing.
    ///
    /// # Errors
    /// File-system grants without `--permission`, as Node refuses them.
    pub fn apply(self) -> Result<(), FlagError> {
        if !self.permission && !(self.read.is_empty() && self.write.is_empty()) {
            return Err(FlagError::MissingPermission);
        }
        if !self.argv.is_empty() {
            let _ = ARGV.set(self.argv);
        }
        if !self.permission {
            return Ok(());
        }
        let mut warnings = Vec::new();
        for (on, flag) in [
            (self.addons, "--allow-addons"),
            (self.child, "--allow-child-process"),
            (self.wasi, "--allow-wasi"),
            (self.worker, "--allow-worker"),
        ] {
            if on {
                warnings.push((
                    "SecurityWarning",
                    alloc::format!(
                        "The flag {flag} must be used with extreme caution. It could invalidate the permission model."
                    ),
                ));
            }
        }
        // (Node 20.7 stopped splitting on commas; a lone flag holding one
        // is warned about.)
        for (list, flag) in [
            (&self.read, "--allow-fs-read"),
            (&self.write, "--allow-fs-write"),
        ] {
            if list.len() == 1 && list[0].contains(',') {
                warnings.push((
                    "Warning",
                    alloc::format!(
                        "The {flag} CLI flag has changed. Passing a comma-separated list of paths is no longer valid. Documentation can be found at https://nodejs.org/api/permissions.html#file-system-permissions"
                    ),
                ));
            }
        }
        let cwd = cwd();
        let _ = MODEL.set(Model {
            read: Grant::of(&self.read, &cwd),
            write: Grant::of(&self.write, &cwd),
            child: self.child,
            worker: self.worker,
            wasi: self.wasi,
            addons: self.addons,
            warnings,
        });
        Ok(())
    }
}

/// Puts the model's JavaScript half on the host object `h` when there were
/// permission flags: `h.permission = { argv }` (for
/// `process.execArgv`), and with `--permission` also `has(scope,
/// reference)`, `check(kind[, path])` (for the entry points written in
/// JavaScript) and `warnings` (`[type, message]` pairs to emit at start-up).
pub(crate) fn install(interp: &mut Interp, h: Handle) {
    // (Flags given only in `NODE_OPTIONS` leave `process.execArgv` empty.)
    let argv = match (ARGV.get(), MODEL.get()) {
        (None, None) => return,
        (argv, _) => argv.map_or(&[][..], Vec::as_slice),
    };
    let obj = interp.with_ctx(|cx| {
        let obj = cx.new_object();
        let list = argv.iter().map(|a| cx.string(a)).collect();
        let list = cx.new_array(list);
        cx.set(obj, "argv", list);
        if let Some(m) = MODEL.get() {
            let has = cx.register_fn("has", 2, js_has);
            cx.set(obj, "has", has);
            let check = cx.register_fn("check", 2, js_check);
            cx.set(obj, "check", check);
            let pairs = m
                .warnings
                .iter()
                .map(|(ty, msg)| {
                    let pair = alloc::vec![cx.string(ty), cx.string(msg)];
                    cx.new_array(pair)
                })
                .collect();
            let warnings = cx.new_array(pairs);
            cx.set(obj, "warnings", warnings);
        }
        obj
    });
    interp.realm_mut().set_property(h, "permission", obj);
}

/// `h.permission.has(scope, reference)`: [`Model::has`] (the JavaScript
/// half has checked the arguments' types).
fn js_has(cx: &mut Ctx<'_>, _this: NanBox, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let Some(m) = MODEL.get() else {
        return Ok(NanBox::boolean(true));
    };
    let scope = cx.to_string(arg(args, 0))?;
    let r = arg(args, 1);
    let reference = if r.is_undefined() || r.is_null() {
        None
    } else {
        Some(cx.to_string(r)?)
    };
    Ok(NanBox::boolean(m.has(&scope, reference.as_deref())))
}

/// `h.permission.check(kind[, path])`: throws the refusal of `kind` —
/// `fs.read` / `fs.write` of `path`, `child`, `worker`, `wasi`, `addon` (as
/// `ERR_DLOPEN_DISABLED`) or `binding` (always refused) — for the entry
/// points written in JavaScript.
fn js_check(cx: &mut Ctx<'_>, _this: NanBox, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let Some(m) = MODEL.get() else {
        return Ok(NanBox::undefined());
    };
    let refused = match cx.to_string(arg(args, 0))?.as_str() {
        k @ ("fs.read" | "fs.write") => {
            let access = if k == "fs.read" {
                Access::Read
            } else {
                Access::Write
            };
            let p = cx.to_string(arg(args, 1))?;
            m.fs_refusal(&[(access, &p)])
        }
        "child" => (!m.child).then(|| Denied::scope(Scope::ChildProcess)),
        "worker" => (!m.worker).then(|| Denied::scope(Scope::WorkerThreads)),
        "wasi" => (!m.wasi).then(|| Denied::scope(Scope::Wasi)),
        "binding" => Some(Denied::bare("process.binding")),
        "addon" if !m.addons => {
            let e = cx.error("Cannot load native addon because loading addons is disabled.");
            let c = cx.string("ERR_DLOPEN_DISABLED");
            cx.set(e, "code", c);
            return Err(e);
        }
        _ => None,
    };
    match refused {
        Some(d) => Err(d.to_js(cx)),
        None => Ok(NanBox::undefined()),
    }
}

fn arg(args: &[NanBox], i: usize) -> NanBox {
    args.get(i).copied().unwrap_or(NanBox::undefined())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn grant(values: &[&str], cwd: &str) -> Grant {
        let v: Vec<String> = values.iter().map(|s| s.to_string()).collect();
        Grant::of(&v, cwd)
    }

    #[cfg(unix)]
    #[test]
    fn rules_follow_nodes_path_forms() {
        let dir = std::env::temp_dir();
        // macOS's temp dir ends in `/`, which `{dir}x` below must not keep.
        let dir = dir.to_string_lossy();
        let dir = dir.trim_end_matches('/');
        // An existing directory grants itself and what is under it.
        let g = grant(&[&dir], "/");
        assert!(g.allows(&dir));
        assert!(g.allows(&alloc::format!("{dir}/x/y")));
        assert!(!g.allows(&alloc::format!("{dir}x")));
        assert!(!g.covers_everything());
        // A `*` grants the prefix before it; the rest is ignored.
        let g = grant(&["/nx/b*/c"], "/");
        assert_eq!(g.rules, [Rule::Under(String::from("/nx/b"))]);
        assert!(g.allows("/nx/b") && g.allows("/nx/bx") && g.allows("/nx/b/c"));
        assert!(!g.allows("/nx"));
        let g = grant(&["/nx/*"], "/");
        assert!(g.allows("/nx") && g.allows("/nx/a") && !g.allows("/nxa"));
        // Anything else is that path alone, relative ones from `cwd`.
        let g = grant(&["nope/f.txt"], "/base");
        assert_eq!(g.rules, [Rule::Exact(String::from("/base/nope/f.txt"))]);
        assert!(g.allows("/base/nope/f.txt"));
        assert!(!g.allows("/base/nope/f.txt/x") && !g.allows("/base/nope"));
        // `*` and the root grant every path.
        assert!(grant(&["*"], "/").covers_everything());
        assert!(grant(&["/"], "/x").covers_everything());
        assert!(grant(&["/"], "/x").allows("/etc/passwd"));
    }

    #[cfg(unix)]
    #[test]
    fn checked_paths_are_resolved_lexically() {
        assert_eq!(resolve("d/sub/../f.txt", "/base"), "/base/d/f.txt");
        assert_eq!(resolve("d/../d2/x", "/base"), "/base/d2/x");
        assert_eq!(resolve("/a//b/./c/", "/base"), "/a/b/c");
        assert_eq!(resolve("", "/base"), "/base");
    }

    #[cfg(unix)]
    #[test]
    fn has_answers_as_node() {
        let m = Model {
            read: grant(&["*"], "/"),
            write: grant(&["/w/*"], "/"),
            child: true,
            worker: false,
            wasi: false,
            addons: true,
            warnings: Vec::new(),
        };
        assert!(m.has("fs.read", None) && m.has("fs.read", Some("/x")));
        assert!(m.has("fs.write", Some("/w/a")) && !m.has("fs.write", Some("/x")));
        assert!(!m.has("fs.write", None));
        // `fs` is every path read and written, whatever the reference.
        assert!(!m.has("fs", Some("/w/a")) && !m.has("fs", None));
        assert!(m.has("child", None) && !m.has("worker", None) && !m.has("wasi", None));
        assert!(!m.has("addon", None) && !m.has("FS.READ", None));
        assert_eq!(
            m.fs_refusal(&[
                (Access::Read, "/x"),
                (Access::Write, "/x"),
                (Access::Write, "/y")
            ]),
            Some(Denied::fs(Access::Write, "/x"))
        );
    }

    #[test]
    fn flags_parse_as_node_spells_them() {
        let args: Vec<String> = [
            "--permission",
            "--allow-fs-read",
            "/a",
            "--allow-fs-write=/b",
            "x.js",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let mut f = Flags::default();
        assert_eq!(f.take(&args, 0), Ok(1));
        assert_eq!(f.take(&args, 1), Ok(2));
        assert_eq!(f.take(&args, 3), Ok(1));
        assert_eq!(f.take(&args, 4), Ok(0));
        assert_eq!(f.argv, args[..4]);
        assert!(f.permission && f.read == ["/a"] && f.write == ["/b"]);
        let mut f = Flags::default();
        let missing = [String::from("--allow-fs-read="), String::from("x.js")];
        assert_eq!(
            f.take(&missing, 0),
            Err(FlagError::MissingValue(String::from("--allow-fs-read=")))
        );
        let mut f = Flags::default();
        f.take_env("--experimental-permission --allow-worker")
            .expect("flags");
        assert!(f.permission && f.worker && f.argv.is_empty());
        let mut f = Flags::default();
        f.take_env("--allow-fs-write=/x").expect("flags");
        assert_eq!(f.apply(), Err(FlagError::MissingPermission));
    }
}
