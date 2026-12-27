//! Node-style module **resolution** (ROADMAP §4.2): how a specifier written in
//! `require(…)` or `import … from "…"` names a file, and which module format
//! that file has.
//!
//! - `node:x` (and a bare `x` that is a builtin's name) is a builtin module.
//! - A relative / absolute path (`./a`, `../b`, `/c`, `file://…`) is a file.
//!   `require` probes `""`, `.js`, `.json`, `.node`, `.ts`, `.mts`, `.cts`, then a directory's
//!   `package.json` `main` and `index.*`; an ESM import uses the exact path
//!   and falls back to the same probing (Node would reject the extensionless
//!   form — accepting it is a deliberate leniency, as Bun does).
//! - `#name` is looked up in the nearest `package.json` `imports` map.
//! - Anything else is a package: a self-reference (the nearest `package.json`
//!   has that `name` and an `exports` map), or `node_modules/<name>` found by
//!   walking up from the referrer's directory — and for `require`, then in
//!   the global folders (`NODE_PATH`'s, `$HOME/.node_modules`,
//!   `$HOME/.node_libraries`, `$PREFIX/lib/node`: [`Resolver::set_global_paths`]),
//!   where a plain `<name>.js` file counts too. A package with an `exports`
//!   map is reachable *only* through it (conditional exports with the
//!   `require` / `import`, `node` and `default` conditions, `*` subpath
//!   patterns, `null` exclusions); one without falls back to `main` / plain
//!   subpaths.
//!
//! The format of a file follows its extension (`.mjs` / `.mts` ESM, `.cjs` /
//! `.cts` CommonJS, `.json`, `.node` addon, `.wasm` WebAssembly); a `.js` /
//! `.ts` (or other) file follows the `type` of the nearest `package.json`,
//! and with no `type` its syntax decides (module syntax ⇒ ESM, as Node's
//! syntax detection does).
//!
//! TypeScript files (ROADMAP §4.6) take part like JavaScript ones: probing
//! also tries `.ts` / `.mts` / `.cts` (and `index.ts`), and a missing
//! `x.js` / `x.mjs` / `x.cjs` falls back to `x.ts` / `x.mts` / `x.cts`, the
//! way TypeScript sources name their siblings. [`read_source`] serves their
//! type-stripped text.
//!
//! This is original code written from the behaviour Node documents; it holds no
//! engine state and only reads the filesystem.

use alloc::collections::BTreeMap;
use alloc::rc::Rc;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::cell::RefCell;
use std::path::{Path, PathBuf};

// ---------------------------------------------------------------------------
// A minimal JSON reader for package.json (object key order is kept: it is the
// priority order of conditional exports).
// ---------------------------------------------------------------------------

/// A parsed JSON value.
#[derive(Clone, Debug, PartialEq)]
pub enum Json {
    /// `null`
    Null,
    /// `true` / `false`
    Bool(bool),
    /// A number.
    Num(f64),
    /// A string.
    Str(String),
    /// An array.
    Arr(Vec<Json>),
    /// An object, in source key order.
    Obj(Vec<(String, Json)>),
}

impl Json {
    /// Parses a complete JSON text (`None` if it is malformed).
    #[must_use]
    pub fn parse(text: &str) -> Option<Json> {
        let mut p = JsonParser {
            s: text.trim_start_matches('\u{feff}').as_bytes(),
            i: 0,
        };
        let v = p.value(0)?;
        p.ws();
        (p.i == p.s.len()).then_some(v)
    }

    /// The member `key` of an object (the last one, if repeated).
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Obj(m) => m.iter().rev().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    /// The string value, if this is a string.
    #[must_use]
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Json::Str(s) => Some(s),
            _ => None,
        }
    }
}

struct JsonParser<'a> {
    s: &'a [u8],
    i: usize,
}

impl JsonParser<'_> {
    fn ws(&mut self) {
        while self.i < self.s.len() && matches!(self.s[self.i], b' ' | b'\t' | b'\n' | b'\r') {
            self.i += 1;
        }
    }

    fn eat(&mut self, b: u8) -> bool {
        self.ws();
        if self.s.get(self.i) == Some(&b) {
            self.i += 1;
            true
        } else {
            false
        }
    }

    fn lit(&mut self, word: &str, v: Json) -> Option<Json> {
        if self.s[self.i..].starts_with(word.as_bytes()) {
            self.i += word.len();
            Some(v)
        } else {
            None
        }
    }

    fn value(&mut self, depth: u32) -> Option<Json> {
        if depth > 256 {
            return None;
        }
        self.ws();
        match *self.s.get(self.i)? {
            b'n' => self.lit("null", Json::Null),
            b't' => self.lit("true", Json::Bool(true)),
            b'f' => self.lit("false", Json::Bool(false)),
            b'"' => self.string().map(Json::Str),
            b'[' => {
                self.i += 1;
                let mut items = Vec::new();
                if self.eat(b']') {
                    return Some(Json::Arr(items));
                }
                loop {
                    items.push(self.value(depth + 1)?);
                    if self.eat(b']') {
                        return Some(Json::Arr(items));
                    }
                    if !self.eat(b',') {
                        return None;
                    }
                }
            }
            b'{' => {
                self.i += 1;
                let mut members = Vec::new();
                if self.eat(b'}') {
                    return Some(Json::Obj(members));
                }
                loop {
                    self.ws();
                    let k = self.string()?;
                    if !self.eat(b':') {
                        return None;
                    }
                    let v = self.value(depth + 1)?;
                    members.push((k, v));
                    if self.eat(b'}') {
                        return Some(Json::Obj(members));
                    }
                    if !self.eat(b',') {
                        return None;
                    }
                }
            }
            _ => self.number(),
        }
    }

    fn number(&mut self) -> Option<Json> {
        let start = self.i;
        while self.i < self.s.len()
            && matches!(
                self.s[self.i],
                b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E'
            )
        {
            self.i += 1;
        }
        let text = core::str::from_utf8(&self.s[start..self.i]).ok()?;
        text.parse::<f64>().ok().map(Json::Num)
    }

    fn hex4(&mut self) -> Option<u32> {
        let h = self.s.get(self.i..self.i + 4)?;
        self.i += 4;
        u32::from_str_radix(core::str::from_utf8(h).ok()?, 16).ok()
    }

    fn string(&mut self) -> Option<String> {
        if self.s.get(self.i) != Some(&b'"') {
            return None;
        }
        self.i += 1;
        let mut out: Vec<u8> = Vec::new();
        loop {
            let b = *self.s.get(self.i)?;
            self.i += 1;
            match b {
                b'"' => return String::from_utf8(out).ok(),
                b'\\' => {
                    let e = *self.s.get(self.i)?;
                    self.i += 1;
                    let c = match e {
                        b'"' => '"',
                        b'\\' => '\\',
                        b'/' => '/',
                        b'b' => '\u{8}',
                        b'f' => '\u{c}',
                        b'n' => '\n',
                        b'r' => '\r',
                        b't' => '\t',
                        b'u' => {
                            let mut cp = self.hex4()?;
                            if (0xD800..0xDC00).contains(&cp)
                                && self.s.get(self.i..self.i + 2) == Some(b"\\u")
                            {
                                self.i += 2;
                                let lo = self.hex4()?;
                                cp = 0x10000
                                    + ((cp - 0xD800) << 10)
                                    + (lo.wrapping_sub(0xDC00) & 0x3FF);
                            }
                            char::from_u32(cp).unwrap_or('\u{fffd}')
                        }
                        _ => return None,
                    };
                    let mut buf = [0u8; 4];
                    out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
                }
                _ => out.push(b),
            }
        }
    }
}

// ---------------------------------------------------------------------------
// package.json
// ---------------------------------------------------------------------------

/// The fields of a `package.json` that resolution reads.
#[derive(Debug)]
pub struct PackageJson {
    /// The directory holding the `package.json`.
    pub dir: PathBuf,
    /// `name`
    pub name: Option<String>,
    /// `main`
    pub main: Option<String>,
    /// `type` (`"module"` / `"commonjs"`)
    pub ty: Option<String>,
    /// `exports`
    pub exports: Option<Json>,
    /// `imports`
    pub imports: Option<Json>,
}

/// Which loader asks: it picks the condition set (`require` vs `import`) and
/// the file-probing rules.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    /// `require(…)` / `require.resolve(…)`.
    Require,
    /// A static or dynamic ESM `import`.
    Import,
}

impl Kind {
    fn conditions(self) -> &'static [&'static str] {
        match self {
            Kind::Require => &["require", "node", "default"],
            Kind::Import => &["import", "node", "default"],
        }
    }
}

/// What a specifier names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Resolved {
    /// A builtin module (`node:path`, or bare `path`), by its bare name.
    Builtin(String),
    /// A file, by its canonical absolute path.
    File(PathBuf),
}

/// A resolution failure, with Node's error `code`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolveError {
    /// `MODULE_NOT_FOUND`, `ERR_PACKAGE_PATH_NOT_EXPORTED`, …
    pub code: &'static str,
    /// A readable message.
    pub message: String,
    /// For `ERR_ACCESS_DENIED` (the permission model): the file whose read
    /// it refused.
    pub resource: Option<String>,
}

impl ResolveError {
    fn new(code: &'static str, message: String) -> Self {
        ResolveError {
            code,
            message,
            resource: None,
        }
    }

    fn not_found(spec: &str, base: &Path) -> Self {
        Self::new(
            "MODULE_NOT_FOUND",
            alloc::format!("Cannot find module '{spec}' from '{}'", base.display()),
        )
    }

    /// Under `--permission`, the refusal to read the `package.json` of the
    /// package directory `dir`, which Node reads first to resolve the
    /// package: its `ERR_ACCESS_DENIED`.
    fn refused(dir: &Path) -> Option<Self> {
        #[cfg(feature = "module")]
        if super::permission::enabled() {
            let p = dir.join("package.json").to_string_lossy().into_owned();
            if super::permission::fs_refusal(&[(super::permission::Access::Read, &p)]).is_some() {
                return Some(ResolveError {
                    code: "ERR_ACCESS_DENIED",
                    message: String::from("Access to this API has been restricted"),
                    resource: Some(p),
                });
            }
        }
        #[cfg(not(feature = "module"))]
        let _ = dir;
        None
    }
}

/// A module's format.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Format {
    /// CommonJS (`require` / `module.exports`).
    CommonJs,
    /// An ECMAScript module.
    Module,
    /// A JSON document.
    Json,
    /// A native addon (`.node`) — not loadable by this pure-Rust runtime.
    Addon,
    /// A WebAssembly module (`.wasm`), which an `import` instantiates.
    Wasm,
}

impl Format {
    /// The name the CommonJS loader prelude switches on.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Format::CommonJs => "commonjs",
            Format::Module => "module",
            Format::Json => "json",
            Format::Addon => "addon",
            Format::Wasm => "wasm",
        }
    }
}

/// Whether `source` reads as ES-module code: a top-level `import`/`export`
/// declaration, or it fails to parse as a script but parses as a module
/// (top-level `await`, `import.meta`), or its CommonJS compile fails first on
/// module syntax. This is the syntax detection Node applies
/// to a file with no explicit format.
#[must_use]
pub fn looks_like_esm(source: &str) -> bool {
    if !["import", "export", "await"]
        .iter()
        .any(|k| has_keyword_candidate(source, k))
    {
        return false;
    }
    match crate::parser::Parser::parse_program(source) {
        Ok(program) => program.source_type == crate::ast::SourceType::Module,
        // (Or, as Node's retry, its CommonJS compile fails first on module
        // syntax — an `import` statement, `export`, `import.meta` — though
        // it has a syntax error as a module too: the module's is reported.)
        Err(_) => {
            crate::parser::Parser::parse_module(source).is_ok() || fails_on_module_syntax(source)
        }
    }
}

/// The parameters of the function a CommonJS module body is compiled as.
pub(crate) const CJS_WRAPPER_PARAMS: [&str; 5] =
    ["exports", "require", "module", "__filename", "__dirname"];

/// Whether `msg`, a CommonJS module's syntax error worded as V8's, is about
/// module syntax: an `import` statement, `export`, `import.meta` — and with
/// `with_await`, a top-level `await` too.
pub(crate) fn is_module_syntax_message(msg: &str, with_await: bool) -> bool {
    matches!(
        msg,
        "Cannot use import statement outside a module"
            | "Unexpected token 'export'"
            | "Cannot use 'import.meta' outside a module"
    ) || (with_await
        && msg == "await is only valid in async functions and the top level bodies of modules")
}

/// Whether `src`, compiled as a CommonJS module body, fails first on module
/// syntax (an `import` statement, `export`, `import.meta`): Node then
/// retries an undeclared `.js` file as an ES module.
#[must_use]
pub fn fails_on_module_syntax(src: &str) -> bool {
    let mut text = String::with_capacity(src.len() + 80);
    text.push_str("(function (");
    text.push_str(&CJS_WRAPPER_PARAMS.join(", "));
    text.push_str(") {");
    text.push_str(src);
    text.push_str("\n})");
    let Err(e) = crate::parser::Parser::parse_program(&text) else {
        return false;
    };
    if is_module_syntax_message(&e.js_message(text.as_bytes()), false) {
        return true;
    }
    // (The parser reports a script's `import.meta` once the whole text
    // parsed; V8 reports it where it is, so one ahead of the error counts.)
    let Some(at) = e.span().map(|s| s.start as usize) else {
        return false;
    };
    use crate::lexer::{Keyword, Lexer, TokenKind};
    let Ok(tokens) = Lexer::new(&text).tokenize() else {
        return false;
    };
    tokens
        .windows(3)
        .take_while(|w| (w[0].span.start as usize) < at)
        .any(|w| {
            w[0].kind == TokenKind::Keyword(Keyword::Import)
                && w[1].kind == TokenKind::Dot
                && w[2].kind == TokenKind::Identifier
                && w[2].text(text.as_bytes()) == b"meta"
        })
}

/// Whether `kw` occurs in `source` where it could be that keyword token: not
/// inside a longer ASCII identifier (`exports`, `imported`) and not as a
/// property name after a single `.` (`module.exports`) — the cheap test that
/// spares a CommonJS file the parse. Anything else (a comment, a string, a
/// non-ASCII neighbour) counts, and the parse decides.
fn has_keyword_candidate(source: &str, kw: &str) -> bool {
    let b = source.as_bytes();
    let ident = |c: u8| c.is_ascii_alphanumeric() || c == b'_' || c == b'$';
    let mut from = 0;
    while let Some(i) = source[from..].find(kw) {
        let at = from + i;
        let end = at + kw.len();
        from = at + 1;
        let before = at.checked_sub(1).map(|j| b[j]);
        let after = b.get(end).copied();
        if before.is_some_and(ident) || after.is_some_and(ident) {
            continue;
        }
        // `x.import` is a property name; `...await x` (a spread) is not.
        if before == Some(b'.') && (at < 2 || b[at - 2] != b'.') {
            continue;
        }
        return true;
    }
    false
}

/// The TypeScript file a missing `.js` / `.mjs` / `.cjs` path stands for —
/// `./a.js` written in TypeScript source names `./a.ts` (`.mts`, `.cts`), as
/// `tsc`'s module resolution has it.
fn ts_sibling(p: &Path) -> Option<PathBuf> {
    let s = p.as_os_str().to_str()?;
    let (stem, ext) = [(".js", ".ts"), (".mjs", ".mts"), (".cjs", ".cts")]
        .iter()
        .find_map(|(js, ts)| s.strip_suffix(js).map(|stem| (stem, *ts)))?;
    let c = PathBuf::from(alloc::format!("{stem}{ext}"));
    c.is_file().then(|| canonical(&c))
}

/// Why [`read_source`] failed.
#[derive(Debug)]
pub enum SourceError {
    /// The file could not be read.
    Io(std::io::Error),
    /// A TypeScript file whose type syntax could not be stripped (the
    /// message carries `path:line:column`).
    Syntax(String),
}

impl core::fmt::Display for SourceError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            SourceError::Io(e) => write!(f, "{e}"),
            SourceError::Syntax(m) => f.write_str(m),
        }
    }
}

/// The JavaScript text of the module file at `path`: the file itself, or —
/// for a TypeScript file (`.ts`, `.mts`, `.cts`) — the file with its type
/// syntax erased ([`crate::ts_strip`]). A `.tsx` file is refused (JSX is not
/// supported).
///
/// # Errors
/// A read failure, or a TypeScript file that cannot be stripped.
pub fn read_source(path: &Path) -> Result<String, SourceError> {
    let p = path.to_string_lossy();
    if p.ends_with(".tsx") {
        return Err(SourceError::Syntax(alloc::format!(
            "{p}: .tsx files (TypeScript with JSX) are not supported"
        )));
    }
    let text = std::fs::read_to_string(path).map_err(SourceError::Io)?;
    if !crate::ts_strip::is_ts_path(&p) {
        return Ok(text);
    }
    crate::ts_strip::strip_types(&text)
        .map_err(|e| SourceError::Syntax(alloc::format!("{p}:{e} (TypeScript)")))
}

/// The resolver: the set of builtin module names plus caches of the
/// `package.json` files and file formats it has looked at.
#[derive(Default)]
pub struct Resolver {
    /// Builtin module names → their export names (for the ESM facade).
    builtins: RefCell<BTreeMap<String, Vec<String>>>,
    packages: RefCell<BTreeMap<PathBuf, Option<Rc<PackageJson>>>>,
    formats: RefCell<BTreeMap<PathBuf, Format>>,
    /// The folders `require` looks a package up in after the `node_modules`
    /// walk, in order.
    global_paths: RefCell<Vec<PathBuf>>,
    /// The import map ES module imports go through first, if any.
    import_map: RefCell<Option<Rc<ImportMap>>>,
}

/// Canonicalises `p` (falling back to `p` itself).
/// On Windows without the verbatim `\\?\` prefix `canonicalize` adds.
fn canonical(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).map_or_else(|_| p.to_path_buf(), super::winpath::clean_path)
}

impl Resolver {
    /// A resolver with no builtins registered yet.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the global folders `require` looks a package up in after the
    /// `node_modules` walk (Node's `Module.globalPaths`): `NODE_PATH`'s
    /// entries, then `$HOME/.node_modules`, `$HOME/.node_libraries` and
    /// `$PREFIX/lib/node`. An ES module `import` does not use them.
    pub fn set_global_paths(&self, paths: Vec<PathBuf>) {
        *self.global_paths.borrow_mut() = paths;
    }

    /// Sets the import map ES module imports go through first
    /// ([`Self::map_import`]).
    pub fn set_import_map(&self, map: ImportMap) {
        *self.import_map.borrow_mut() = Some(Rc::new(map));
    }

    /// What the import map (if any) maps `specifier`, imported from the
    /// module at URL `referrer`, to: `None` when it has no entry for it.
    ///
    /// # Errors
    /// The import map blocks the specifier.
    pub fn map_import(&self, specifier: &str, referrer: &str) -> Result<Option<String>, String> {
        let map = self.import_map.borrow().clone();
        map.map_or(Ok(None), |m| m.resolve(specifier, referrer))
    }

    /// Whether an import map is set.
    #[must_use]
    pub fn has_import_map(&self) -> bool {
        self.import_map.borrow().is_some()
    }

    /// Registers builtin `name` with its export names.
    pub fn add_builtin(&self, name: &str, exports: Vec<String>) {
        self.builtins.borrow_mut().insert(name.to_string(), exports);
    }

    /// The export names of builtin `name`, if it is one.
    #[must_use]
    pub fn builtin_exports(&self, name: &str) -> Option<Vec<String>> {
        self.builtins.borrow().get(name).cloned()
    }

    /// Whether `name` is a registered builtin.
    #[must_use]
    pub fn is_builtin(&self, name: &str) -> bool {
        self.builtins.borrow().contains_key(name)
    }

    /// The registered builtin names, sorted.
    #[must_use]
    pub fn builtin_names(&self) -> Vec<String> {
        self.builtins.borrow().keys().cloned().collect()
    }

    /// The parsed `package.json` in `dir`, if there is a readable one.
    pub fn read_package(&self, dir: &Path) -> Option<Rc<PackageJson>> {
        if let Some(hit) = self.packages.borrow().get(dir) {
            return hit.clone();
        }
        let parsed = std::fs::read_to_string(dir.join("package.json"))
            .ok()
            .and_then(|t| Json::parse(&t))
            .map(|j| {
                let s = |k: &str| j.get(k).and_then(Json::as_str).map(String::from);
                Rc::new(PackageJson {
                    dir: dir.to_path_buf(),
                    name: s("name"),
                    main: s("main"),
                    ty: s("type"),
                    exports: j.get("exports").cloned(),
                    imports: j.get("imports").cloned(),
                })
            });
        self.packages
            .borrow_mut()
            .insert(dir.to_path_buf(), parsed.clone());
        parsed
    }

    /// The package scope of `dir`: the nearest `package.json` at or above it,
    /// not looking past a `node_modules` directory.
    pub fn nearest_package(&self, dir: &Path) -> Option<Rc<PackageJson>> {
        let mut cur = Some(dir);
        while let Some(d) = cur {
            if d.file_name().is_some_and(|n| n == "node_modules") {
                return None;
            }
            if let Some(p) = self.read_package(d) {
                return Some(p);
            }
            cur = d.parent();
        }
        None
    }

    /// The format of the file at `path` (see the module docs).
    pub fn format_of(&self, path: &Path) -> Format {
        if let Some(f) = self.formats.borrow().get(path) {
            return *f;
        }
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        let f = match ext {
            "mjs" | "mts" => Format::Module,
            "cjs" | "cts" => Format::CommonJs,
            "json" => Format::Json,
            "node" => Format::Addon,
            "wasm" => Format::Wasm,
            _ => {
                let scope = path.parent().and_then(|d| self.nearest_package(d));
                match scope.as_ref().and_then(|p| p.ty.as_deref()) {
                    Some("module") => Format::Module,
                    Some("commonjs") => Format::CommonJs,
                    // A `.ts` file's syntax is detected on its stripped text.
                    _ => match read_source(path) {
                        Ok(src) if looks_like_esm(&src) => Format::Module,
                        _ => Format::CommonJs,
                    },
                }
            }
        };
        self.formats.borrow_mut().insert(path.to_path_buf(), f);
        f
    }

    /// Whether the nearest package scope of `path` declares a `type` explicitly.
    #[must_use]
    pub fn declared_type(&self, path: &Path) -> Option<String> {
        path.parent()
            .and_then(|d| self.nearest_package(d))
            .and_then(|p| p.ty.clone())
    }

    /// Resolves `spec` as written in a module whose directory is `base`.
    ///
    /// # Errors
    /// A [`ResolveError`] when nothing matches.
    pub fn resolve(&self, spec: &str, base: &Path, kind: Kind) -> Result<Resolved, ResolveError> {
        const SCHEME_ONLY: [&str; 3] = ["test", "test/reporters", "sea"];
        if let Some(name) = spec.strip_prefix("node:") {
            return if self.is_builtin(name) {
                Ok(Resolved::Builtin(name.to_string()))
            } else {
                Err(ResolveError::new(
                    "ERR_UNKNOWN_BUILTIN_MODULE",
                    alloc::format!("No such built-in module: {spec}"),
                ))
            };
        }
        // `node:test` (and `node:test/reporters`, `node:sea`) are reachable
        // only with their scheme, as in Node.
        if self.is_builtin(spec) && !SCHEME_ONLY.contains(&spec) {
            return Ok(Resolved::Builtin(spec.to_string()));
        }
        if let Some(rest) = spec.strip_prefix("file://") {
            let p = PathBuf::from(path_of_file_url(rest));
            return self
                .load_path(&p, kind)
                .ok_or_else(|| ResolveError::not_found(spec, base));
        }
        let win_rel = cfg!(windows) && (spec.starts_with(".\\") || spec.starts_with("..\\"));
        if spec.starts_with('/')
            || spec.starts_with("./")
            || spec.starts_with("../")
            || spec == "."
            || spec == ".."
            || win_rel
            || Path::new(spec).is_absolute()
        {
            let p = base.join(spec);
            return self
                .load_path(&p, kind)
                .ok_or_else(|| ResolveError::not_found(spec, base));
        }
        if spec.starts_with('#') {
            return self.imports_resolve(spec, base, kind);
        }
        self.package_resolve(spec, base, kind)
    }

    /// A file (or directory) path to the file it loads.
    fn load_path(&self, p: &Path, kind: Kind) -> Option<Resolved> {
        if kind == Kind::Import {
            if p.is_file() {
                return Some(Resolved::File(canonical(p)));
            }
            if let Some(ts) = ts_sibling(p) {
                return Some(Resolved::File(ts));
            }
        }
        self.load_as_file(p)
            .or_else(|| self.load_as_directory(p))
            .map(Resolved::File)
    }

    fn load_as_file(&self, p: &Path) -> Option<PathBuf> {
        if p.is_file() {
            return Some(canonical(p));
        }
        let s = p.as_os_str().to_string_lossy();
        for ext in [".js", ".json", ".node", ".ts", ".mts", ".cts"] {
            let c = PathBuf::from(alloc::format!("{s}{ext}"));
            if c.is_file() {
                return Some(canonical(&c));
            }
        }
        ts_sibling(p)
    }

    fn load_index(&self, p: &Path) -> Option<PathBuf> {
        ["index.js", "index.json", "index.node", "index.ts"]
            .iter()
            .map(|f| p.join(f))
            .find(|c| c.is_file())
            .map(|c| canonical(&c))
    }

    fn load_as_directory(&self, p: &Path) -> Option<PathBuf> {
        if !p.is_dir() {
            return None;
        }
        if let Some(main) = self.read_package(p).and_then(|pkg| pkg.main.clone()) {
            let m = p.join(main);
            if let Some(f) = self.load_as_file(&m).or_else(|| self.load_index(&m)) {
                return Some(f);
            }
        }
        self.load_index(p)
    }

    /// A bare specifier: a self-reference, then `node_modules` walk-up.
    fn package_resolve(
        &self,
        spec: &str,
        base: &Path,
        kind: Kind,
    ) -> Result<Resolved, ResolveError> {
        let (name, sub) = split_package_name(spec).ok_or_else(|| {
            ResolveError::new(
                "ERR_INVALID_MODULE_SPECIFIER",
                alloc::format!("Invalid module specifier '{spec}'"),
            )
        })?;
        let subpath = alloc::format!(".{sub}");
        if let Some(pkg) = self.nearest_package(base)
            && pkg.name.as_deref() == Some(name)
            && let Some(exports) = &pkg.exports
        {
            return self.exports_resolve(&pkg.dir, exports, &subpath, kind, spec);
        }
        let mut cur = Some(base);
        while let Some(d) = cur {
            if d.file_name().is_none_or(|n| n != "node_modules")
                && let Some(r) = self.resolve_in(&d.join("node_modules"), name, sub, kind, spec)
            {
                return r;
            }
            cur = d.parent();
        }
        if kind == Kind::Require {
            let globals = self.global_paths.borrow().clone();
            for g in &globals {
                if let Some(r) = self.resolve_in(g, name, sub, kind, spec) {
                    return r;
                }
            }
        }
        Err(ResolveError::not_found(spec, base))
    }

    /// Package `name` (and its subpath `sub`, `""` or `/x`) in the folder
    /// `root` (a `node_modules`, or a global folder): `None` when it is not
    /// there.
    fn resolve_in(
        &self,
        root: &Path,
        name: &str,
        sub: &str,
        kind: Kind,
        spec: &str,
    ) -> Option<Result<Resolved, ResolveError>> {
        let dir = root.join(name);
        // (Node reads the `package.json` first: with the permission model,
        // a refused read is the resolution's error.)
        if let Some(e) = ResolveError::refused(&dir) {
            return Some(Err(e));
        }
        if !dir.is_dir() {
            // `require` takes a file there too (`node_modules/x.js`).
            if kind == Kind::Require && sub.is_empty() {
                return self.load_as_file(&dir).map(|f| Ok(Resolved::File(f)));
            }
            return None;
        }
        let pkg = self.read_package(&dir);
        if let Some(exports) = pkg.as_ref().and_then(|p| p.exports.as_ref()) {
            let subpath = alloc::format!(".{sub}");
            return Some(self.exports_resolve(&dir, exports, &subpath, kind, spec));
        }
        let p = if sub.is_empty() {
            dir
        } else {
            dir.join(&sub[1..])
        };
        self.load_as_file(&p)
            .or_else(|| self.load_as_directory(&p))
            .map(|f| Ok(Resolved::File(f)))
    }

    /// `PACKAGE_EXPORTS_RESOLVE`: `subpath` (`.` or `./x`) through `exports`.
    fn exports_resolve(
        &self,
        pkg_dir: &Path,
        exports: &Json,
        subpath: &str,
        kind: Kind,
        spec: &str,
    ) -> Result<Resolved, ResolveError> {
        let is_subpath_map =
            matches!(exports, Json::Obj(m) if m.first().is_some_and(|(k, _)| k.starts_with('.')));
        let found = if is_subpath_map {
            self.map_resolve(pkg_dir, exports, subpath, kind, false)?
        } else if subpath == "." {
            self.target_resolve(pkg_dir, exports, None, kind, false)?
        } else {
            None
        };
        match found {
            Some(r) => Ok(r),
            None => Err(ResolveError {
                code: "ERR_PACKAGE_PATH_NOT_EXPORTED",
                resource: None,
                message: if subpath == "." {
                    alloc::format!(
                        "No \"exports\" main defined in {}/package.json (resolving '{spec}')",
                        pkg_dir.display()
                    )
                } else {
                    alloc::format!(
                        "Package subpath '{subpath}' is not defined by \"exports\" in {}/package.json (resolving '{spec}')",
                        pkg_dir.display()
                    )
                },
            }),
        }
    }

    /// `PACKAGE_IMPORTS_RESOLVE`: a `#name` through the scope's `imports`.
    fn imports_resolve(
        &self,
        spec: &str,
        base: &Path,
        kind: Kind,
    ) -> Result<Resolved, ResolveError> {
        let not_defined = || ResolveError {
            code: "ERR_PACKAGE_IMPORT_NOT_DEFINED",
            resource: None,
            message: alloc::format!(
                "Package import specifier '{spec}' is not defined (from '{}')",
                base.display()
            ),
        };
        if spec == "#" || spec.starts_with("#/") {
            return Err(not_defined());
        }
        let pkg = self.nearest_package(base).ok_or_else(not_defined)?;
        let Some(imports @ Json::Obj(_)) = &pkg.imports else {
            return Err(not_defined());
        };
        self.map_resolve(&pkg.dir, imports, spec, kind, true)?
            .ok_or_else(not_defined)
    }

    /// Looks `key` up in an exports/imports map: an exact (star-free) key
    /// first, then the best-matching `*` pattern (longest prefix wins, then the
    /// longer key).
    fn map_resolve(
        &self,
        pkg_dir: &Path,
        map: &Json,
        key: &str,
        kind: Kind,
        imports: bool,
    ) -> Result<Option<Resolved>, ResolveError> {
        let Json::Obj(members) = map else {
            return Ok(None);
        };
        if let Some((_, target)) = members
            .iter()
            .rev()
            .find(|(k, _)| k == key && !k.contains('*'))
        {
            return self.target_resolve(pkg_dir, target, None, kind, imports);
        }
        let mut best: Option<(&str, &Json, String)> = None;
        for (k, target) in members {
            let Some((prefix, suffix)) = k.split_once('*') else {
                continue;
            };
            if suffix.contains('*') {
                continue;
            }
            if key.starts_with(prefix)
                && key != prefix
                && key.len() >= k.len()
                && key.ends_with(suffix)
            {
                let better = match &best {
                    None => true,
                    Some((bk, _, _)) => {
                        let bp = bk.find('*').unwrap_or(bk.len());
                        prefix.len() > bp || (prefix.len() == bp && k.len() > bk.len())
                    }
                };
                if better {
                    let matched = key[prefix.len()..key.len() - suffix.len()].to_string();
                    best = Some((k, target, matched));
                }
            }
        }
        match best {
            Some((_, target, matched)) => {
                self.target_resolve(pkg_dir, target, Some(&matched), kind, imports)
            }
            None => Ok(None),
        }
    }

    /// `PACKAGE_TARGET_RESOLVE`: a target string / array / condition object.
    /// `Ok(None)` means "no match here" (a `null` target, or no condition
    /// applied), which lets an enclosing array or condition object go on.
    fn target_resolve(
        &self,
        pkg_dir: &Path,
        target: &Json,
        pattern: Option<&str>,
        kind: Kind,
        imports: bool,
    ) -> Result<Option<Resolved>, ResolveError> {
        match target {
            Json::Str(t) => {
                let t = match pattern {
                    Some(m) => t.replace('*', m),
                    None => t.clone(),
                };
                if let Some(rest) = t.strip_prefix("./") {
                    if rest
                        .split(['/', '\\'])
                        .any(|seg| seg == ".." || seg == "." || seg == "node_modules")
                    {
                        return Err(invalid_target(&t, pkg_dir));
                    }
                    let p = pkg_dir.join(rest);
                    if p.is_file() {
                        Ok(Some(Resolved::File(canonical(&p))))
                    } else {
                        Err(ResolveError::new(
                            "MODULE_NOT_FOUND",
                            alloc::format!("Cannot find module '{}'", p.display()),
                        ))
                    }
                } else if imports
                    && !t.starts_with('/')
                    && !t.starts_with("../")
                    && !t.contains(':')
                {
                    // An `imports` target may name another package.
                    self.package_resolve(&t, pkg_dir, kind).map(Some)
                } else if imports && t.starts_with("node:") {
                    self.resolve(&t, pkg_dir, kind).map(Some)
                } else {
                    Err(invalid_target(&t, pkg_dir))
                }
            }
            Json::Arr(items) => {
                let mut last_err = None;
                for item in items {
                    match self.target_resolve(pkg_dir, item, pattern, kind, imports) {
                        Ok(Some(r)) => return Ok(Some(r)),
                        Ok(None) => {}
                        Err(e) => last_err = Some(e),
                    }
                }
                last_err.map_or(Ok(None), Err)
            }
            Json::Obj(conds) => {
                for (cond, sub) in conds {
                    if cond != "default" && !kind.conditions().contains(&cond.as_str()) {
                        continue;
                    }
                    if let Some(r) = self.target_resolve(pkg_dir, sub, pattern, kind, imports)? {
                        return Ok(Some(r));
                    }
                }
                Ok(None)
            }
            _ => Ok(None),
        }
    }
}

fn invalid_target(t: &str, pkg_dir: &Path) -> ResolveError {
    ResolveError {
        code: "ERR_INVALID_PACKAGE_TARGET",
        resource: None,
        message: alloc::format!(
            "Invalid package target '{t}' in {}/package.json",
            pkg_dir.display()
        ),
    }
}

/// Splits a bare specifier into its package name and the subpath after it
/// (`""` or `"/x/y"`): `lodash/fp` → (`lodash`, `/fp`), `@s/p/x` → (`@s/p`, `/x`).
fn split_package_name(spec: &str) -> Option<(&str, &str)> {
    let end = if spec.starts_with('@') {
        let slash = spec.find('/')?;
        spec[slash + 1..]
            .find('/')
            .map_or(spec.len(), |i| slash + 1 + i)
    } else {
        spec.find('/').unwrap_or(spec.len())
    };
    let name = &spec[..end];
    if name.is_empty()
        || name.starts_with('.')
        || name.contains('\\')
        || name.contains('%')
        || name.ends_with('/')
    {
        return None;
    }
    Some((name, &spec[end..]))
}

/// The path a `file:` URL names (`rest` follows `file://`), with `%XX`
/// escapes decoded.
#[must_use]
pub fn path_of_file_url(rest: &str) -> String {
    if cfg!(windows)
        && let Ok(p) = super::winpath::file_url_to_path(&alloc::format!("file://{rest}"), true)
    {
        return p;
    }
    let rest = rest.strip_prefix("localhost").unwrap_or(rest);
    let rest = rest.split(['?', '#']).next().unwrap_or("");
    let bytes = rest.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |c: u8| char::from(c).to_digit(16);
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(h), Some(l)) = (hex(bytes[i + 1]), hex(bytes[i + 2]))
        {
            out.push((h * 16 + l) as u8);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

// ---------------------------------------------------------------------------
// Import maps (`--import-map=<file>`, the way Deno reads one): the WHATWG
// HTML import map, `imports` and `scopes`, over `file:` URLs.
// ---------------------------------------------------------------------------

/// A specifier map: (normalized specifier key, address — `None` blocks the
/// key), sorted by key in descending order, so a longer prefix comes first.
type SpecifierMap = Vec<(String, Option<String>)>;

/// A parsed import map, its URLs resolved against the map's own URL.
#[derive(Clone, Debug, Default)]
pub struct ImportMap {
    /// The top-level `imports`.
    imports: SpecifierMap,
    /// The `scopes`: (scope prefix URL, its specifier map), sorted by prefix
    /// in descending order.
    scopes: Vec<(String, SpecifierMap)>,
}

impl ImportMap {
    /// Parses the import map JSON `text` whose URL is `base` (a `file:` URL).
    /// An entry whose address is not a URL (or whose key ends in `/` but its
    /// address does not) blocks its key, as the HTML standard has it.
    ///
    /// # Errors
    /// Malformed JSON, or a member of the wrong type.
    pub fn parse(text: &str, base: &str) -> Result<ImportMap, String> {
        let json = Json::parse(text).ok_or("the import map is not valid JSON")?;
        if !matches!(json, Json::Obj(_)) {
            return Err(String::from("the import map must be a JSON object"));
        }
        let imports = match json.get("imports") {
            None => Vec::new(),
            Some(m @ Json::Obj(_)) => specifier_map(m, base),
            Some(_) => {
                return Err(String::from(
                    "the import map's \"imports\" must be an object",
                ));
            }
        };
        let mut scopes = Vec::new();
        match json.get("scopes") {
            None => {}
            Some(Json::Obj(members)) => {
                for (prefix, map) in members {
                    if !matches!(map, Json::Obj(_)) {
                        return Err(alloc::format!(
                            "the import map's scope \"{prefix}\" must be an object"
                        ));
                    }
                    if let Some(prefix) = absolute_url(prefix).or_else(|| url_join(base, prefix)) {
                        scopes.retain(|(p, _): &(String, SpecifierMap)| *p != prefix);
                        scopes.push((prefix, specifier_map(map, base)));
                    }
                }
            }
            Some(_) => {
                return Err(String::from(
                    "the import map's \"scopes\" must be an object",
                ));
            }
        }
        scopes.sort_by(|a, b| b.0.cmp(&a.0));
        Ok(ImportMap { imports, scopes })
    }

    /// What `specifier`, imported from the module at URL `referrer`, maps
    /// to: the URL of the first matching entry of the scopes that contain
    /// `referrer` (innermost first), then of `imports`; `None` when none does.
    ///
    /// # Errors
    /// The entry that matched is blocked, or its prefix match would leave
    /// its address (`../` past it).
    pub fn resolve(&self, specifier: &str, referrer: &str) -> Result<Option<String>, String> {
        let as_url = url_like(specifier, referrer);
        let normalized = as_url.as_deref().unwrap_or(specifier);
        // (A prefix match needs a bare specifier or a hierarchical URL.)
        let prefixable = as_url.as_deref().is_none_or(|u| u.contains("://"));
        for (prefix, map) in &self.scopes {
            let inside = prefix == referrer
                || (prefix.ends_with('/') && referrer.starts_with(prefix.as_str()));
            if inside && let Some(url) = map_match(map, normalized, prefixable, specifier)? {
                return Ok(Some(url));
            }
        }
        map_match(&self.imports, normalized, prefixable, specifier)
    }
}

/// The normalized specifier map of the JSON object `map` (see [`ImportMap::parse`]).
fn specifier_map(map: &Json, base: &str) -> SpecifierMap {
    let Json::Obj(members) = map else {
        return Vec::new();
    };
    let mut out: SpecifierMap = Vec::new();
    for (key, value) in members {
        if key.is_empty() {
            continue;
        }
        let key = url_like(key, base).unwrap_or_else(|| key.clone());
        let address = match value {
            Json::Str(v) => url_like(v, base),
            _ => None,
        }
        .filter(|a| !key.ends_with('/') || a.ends_with('/'));
        out.retain(|(k, _)| *k != key);
        out.push((key, address));
    }
    out.sort_by(|a, b| b.0.cmp(&a.0));
    out
}

/// The entry of `map` that `normalized` (the specifier, as a URL when it is
/// URL-like) matches: exactly, or by a `/`-ended key prefix.
fn map_match(
    map: &SpecifierMap,
    normalized: &str,
    prefixable: bool,
    specifier: &str,
) -> Result<Option<String>, String> {
    let blocked = || alloc::format!("the import map blocks '{specifier}'");
    for (key, address) in map {
        if key == normalized {
            return address.clone().map(Some).ok_or_else(blocked);
        }
        if prefixable && key.ends_with('/') && normalized.starts_with(key.as_str()) {
            let address = address.as_deref().ok_or_else(blocked)?;
            let after = &normalized[key.len()..];
            return match url_join(address, after) {
                Some(url) if url.starts_with(address) => Ok(Some(url)),
                _ => Err(alloc::format!(
                    "the import map's entry for '{key}' cannot resolve '{specifier}' outside {address}"
                )),
            };
        }
    }
    Ok(None)
}

/// `specifier` as a URL when it is URL-like: a path (`/`, `./`, `../`)
/// resolved against `base`, or an absolute URL; `None` for a bare one.
fn url_like(specifier: &str, base: &str) -> Option<String> {
    if specifier.starts_with('/') || specifier.starts_with("./") || specifier.starts_with("../") {
        return url_join(base, specifier);
    }
    absolute_url(specifier)
}

/// `s` when it is an absolute URL (`scheme:…`), its scheme lowercased.
fn absolute_url(s: &str) -> Option<String> {
    let colon = s.find(':')?;
    let scheme = &s[..colon];
    let mut bytes = scheme.bytes();
    let first = bytes.next()?;
    (first.is_ascii_alphabetic()
        && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.')))
    .then(|| alloc::format!("{}{}", scheme.to_ascii_lowercase(), &s[colon..]))
}

/// The relative reference `rel` (a path, maybe with a query or fragment)
/// resolved against the hierarchical URL `base` (`scheme://authority/path`),
/// its `.` / `..` segments removed and the characters a URL path escapes
/// percent-encoded; `None` when `base` is not hierarchical.
fn url_join(base: &str, rel: &str) -> Option<String> {
    let start = base.find("://")? + 3;
    let path_at = base[start..].find('/').map_or(base.len(), |i| start + i);
    let origin = &base[..path_at];
    let base_path = base[path_at..].split(['?', '#']).next().unwrap_or("");
    let cut = rel.find(['?', '#']).unwrap_or(rel.len());
    let (rel_path, suffix) = rel.split_at(cut);
    let joined = if rel_path.starts_with('/') {
        String::from(rel_path)
    } else {
        let dir = base_path.rfind('/').map_or("/", |i| &base_path[..=i]);
        alloc::format!("{dir}{rel_path}")
    };
    let mut segments: Vec<&str> = Vec::new();
    let parts: Vec<&str> = joined.split('/').skip(1).collect();
    for (i, seg) in parts.iter().enumerate() {
        let last = i + 1 == parts.len();
        match *seg {
            "." => {}
            ".." => {
                segments.pop();
            }
            s => segments.push(s),
        }
        if last && matches!(*seg, "." | "..") {
            segments.push("");
        }
    }
    let mut url = String::from(origin);
    for seg in &segments {
        url.push('/');
        for c in seg.chars() {
            if c <= ' ' || matches!(c, '"' | '<' | '>' | '`' | '{' | '}') || !c.is_ascii() {
                let mut buf = [0u8; 4];
                for b in c.encode_utf8(&mut buf).bytes() {
                    url.push_str(&alloc::format!("%{b:02X}"));
                }
            } else {
                url.push(c);
            }
        }
    }
    if segments.is_empty() {
        url.push('/');
    }
    url.push_str(suffix);
    Some(url)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    #[test]
    fn syntax_detection_skips_commonjs_spellings() {
        for cjs in [
            "module.exports = 1;",
            "exports.imported = require('x'); var awaiting;",
            "const a = { exports: 1 }; a.import = 2;",
        ] {
            assert!(!looks_like_esm(cjs), "{cjs}");
        }
        for esm in [
            "export const x = 1;",
            "import x from 'y';",
            "const v = [...await p];",
            "console.log(import.meta.url);",
            "var x = 1;\nexport { x as default };",
            // A line break after `export` is no ASI point.
            "var x = 1; export\n{ x };",
        ] {
            assert!(looks_like_esm(esm), "{esm}");
        }
        // Exporting an undeclared name is an early error in a module, but
        // the CommonJS compile fails first on the `export`: Node retries it
        // as a module (and reports the module's error).
        assert!(looks_like_esm("x = 1; export\n{ x };"));
        // An earlier other syntax error stops the retry.
        assert!(!looks_like_esm("let x = ;\nimport fs from 'fs';"));
        // A keyword only in a comment or string still parses (as a script).
        assert!(!looks_like_esm("// import x\nvar s = 'export';"));
    }

    #[test]
    fn json_keeps_key_order() {
        let j = Json::parse(r#"{"b":1,"a":[true,null,"xA"],"c":{"d":-1.5e1}}"#).unwrap();
        let Json::Obj(m) = &j else { panic!() };
        assert_eq!(
            m.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(),
            ["b", "a", "c"]
        );
        assert_eq!(
            j.get("a"),
            Some(&Json::Arr(vec![
                Json::Bool(true),
                Json::Null,
                Json::Str("xA".into())
            ]))
        );
        assert!(Json::parse("{,}").is_none());
    }

    #[test]
    fn import_maps_resolve_as_the_html_standard_has_it() {
        let map = ImportMap::parse(
            r#"{
                "imports": {
                    "a": "./x/a.mjs",
                    "a/": "./x/a/",
                    "../up/": "/abs/up/",
                    "nope": null,
                    "bare": "y/z.mjs",
                    "dir/": "./file.mjs"
                },
                "scopes": { "./s/": { "a": "./s-a.mjs" }, "file:///m/s/t.mjs": { "a": "./t.mjs" } }
            }"#,
            "file:///m/map.json",
        )
        .unwrap();
        let r = |s: &str, from: &str| map.resolve(s, from);
        let from = "file:///m/main.mjs";
        assert_eq!(r("a", from).unwrap().as_deref(), Some("file:///m/x/a.mjs"));
        assert_eq!(
            r("a/b/c.js", from).unwrap().as_deref(),
            Some("file:///m/x/a/b/c.js")
        );
        // A URL-like key matches the specifier resolved against the referrer.
        assert_eq!(r("../up/q.js", "file:///m/sub/x.mjs").unwrap(), None);
        assert_eq!(r("./up/q.js", "file:///m/sub/x.mjs").unwrap(), None);
        assert_eq!(
            r("../up/q.js", "file:///m/x.mjs").unwrap().as_deref(),
            Some("file:///abs/up/q.js")
        );
        // Scopes, the innermost first; outside them, `imports`.
        assert_eq!(
            r("a", "file:///m/s/u.mjs").unwrap().as_deref(),
            Some("file:///m/s-a.mjs")
        );
        assert_eq!(
            r("a", "file:///m/s/t.mjs").unwrap().as_deref(),
            Some("file:///m/t.mjs")
        );
        assert_eq!(
            r("a/k", "file:///m/s/u.mjs").unwrap().as_deref(),
            Some("file:///m/x/a/k")
        );
        // Blocked: a null address, one that is not a URL, a `/`-ended key
        // whose address is not, a match leaving its address.
        assert!(r("nope", from).is_err());
        assert!(r("bare", from).is_err());
        assert!(r("dir/x", from).is_err());
        assert!(r("a/../../q", from).is_err());
        assert_eq!(r("other", from).unwrap(), None);
        assert_eq!(
            url_join("file:///a/b/c", "../d e/./f/").as_deref(),
            Some("file:///a/d%20e/f/")
        );
        assert_eq!(url_join("file:///a/b", "..").as_deref(), Some("file:///"));
        assert!(ImportMap::parse("[]", "file:///").is_err());
        assert!(ImportMap::parse(r#"{"imports": 1}"#, "file:///").is_err());
    }

    #[test]
    fn package_names_split() {
        assert_eq!(split_package_name("lodash"), Some(("lodash", "")));
        assert_eq!(split_package_name("lodash/fp/x"), Some(("lodash", "/fp/x")));
        assert_eq!(split_package_name("@s/p"), Some(("@s/p", "")));
        assert_eq!(split_package_name("@s/p/x"), Some(("@s/p", "/x")));
        assert_eq!(split_package_name("@s"), None);
    }
}
