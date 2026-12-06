//! A module's **static records** as data (`ROADMAP.md` §2.3 / §4.6, the code
//! cache for ES modules): what the loader reads from a module's AST before it
//! runs — its import / re-export requests in source order (specifiers as
//! written, resolved per load), its local exports, whether it has top-level
//! `await`, and the binding names its environment starts with.
//!
//! The loader builds every JavaScript module record from a [`ModuleStatic`]
//! (scanned from the AST, or decoded from a code-cache entry, where it rides
//! in the compiled unit's `extra` bytes), so a cached module links exactly as
//! a parsed one.

use super::{DEFAULT_LOCAL, ImportBind, attr_type, decl_name, declared_names, export_name};
use crate::ast::{ExportDecl, ImportSpecifier, Program, Stmt};
use alloc::string::{String, ToString};
use alloc::vec::Vec;

/// One dependency request of a module, as written.
pub(super) enum StaticEntry {
    /// `import … from "spec"` (or `import "spec"`).
    Import {
        spec: String,
        type_attr: Option<String>,
        deferred: bool,
        binds: Vec<ImportBind>,
    },
    /// `export { local as exported, … } from "spec"`.
    ReexportNamed {
        spec: String,
        type_attr: Option<String>,
        pairs: Vec<(String, String)>,
    },
    /// `export * [as exported] from "spec"`.
    ExportAll {
        spec: String,
        type_attr: Option<String>,
        exported: Option<String>,
    },
}

/// A module's static records (see the module docs).
pub(super) struct ModuleStatic {
    /// Dependency requests in source order.
    pub(super) entries: Vec<StaticEntry>,
    /// `(exported, local)` pairs of the module's own exports, in source order.
    pub(super) local_exports: Vec<(String, String)>,
    /// `[[HasTLA]]`.
    pub(super) has_tla: bool,
    /// `var` names (start `undefined`).
    pub(super) vars: Vec<String>,
    /// Top-level lexical names, an anonymous default's `*default*` included
    /// (start in their temporal dead zone).
    pub(super) tdz: Vec<String>,
}

/// The static records of the parsed module `program`.
pub(super) fn scan(program: &Program) -> ModuleStatic {
    let mut entries = Vec::new();
    let mut local_exports = Vec::new();
    for stmt in &program.body {
        match stmt {
            Stmt::Import(decl) => {
                let binds = decl
                    .specifiers
                    .iter()
                    .map(|s| match s {
                        ImportSpecifier::Default(id) => ImportBind::Default(id.name.to_string()),
                        ImportSpecifier::Namespace(id) => {
                            ImportBind::Namespace(id.name.to_string())
                        }
                        ImportSpecifier::Named { imported, local } => ImportBind::Named {
                            imported: export_name(imported),
                            local: local.name.to_string(),
                        },
                        ImportSpecifier::Source(id) => ImportBind::Source(id.name.to_string()),
                    })
                    .collect();
                entries.push(StaticEntry::Import {
                    spec: decl.source.to_string(),
                    type_attr: attr_type(&decl.attributes),
                    deferred: decl.deferred,
                    binds,
                });
            }
            Stmt::Export(ExportDecl::Named {
                specifiers,
                source: Some(src),
                attributes,
                ..
            }) => entries.push(StaticEntry::ReexportNamed {
                spec: src.to_string(),
                type_attr: attr_type(attributes),
                pairs: specifiers
                    .iter()
                    .map(|sp| (export_name(&sp.local), export_name(&sp.exported)))
                    .collect(),
            }),
            Stmt::Export(ExportDecl::Named {
                specifiers,
                source: None,
                ..
            }) => {
                for sp in specifiers {
                    local_exports.push((export_name(&sp.exported), export_name(&sp.local)));
                }
            }
            Stmt::Export(ExportDecl::All {
                exported,
                source: src,
                attributes,
                ..
            }) => entries.push(StaticEntry::ExportAll {
                spec: src.to_string(),
                type_attr: attr_type(attributes),
                exported: exported.as_ref().map(export_name),
            }),
            Stmt::Export(ExportDecl::Default { declaration, .. }) => {
                // A *named* `export default function f` / `class C` exports
                // the `f` / `C` binding itself (a live binding); an anonymous
                // default binds the synthetic `*default*` slot.
                let local = decl_name(declaration).map_or_else(
                    || DEFAULT_LOCAL.to_string(),
                    alloc::string::ToString::to_string,
                );
                local_exports.push(("default".to_string(), local));
            }
            Stmt::Export(ExportDecl::Decl { declaration, .. }) => {
                for name in declared_names(declaration) {
                    local_exports.push((name.clone(), name));
                }
            }
            _ => {}
        }
    }
    let mut vars = Vec::new();
    super::super::collect_var_names(&program.body, &mut vars);
    let vars = vars.into_iter().map(String::from).collect();
    let mut tdz = Vec::new();
    for stmt in &program.body {
        let inner = match stmt {
            Stmt::Export(
                ExportDecl::Decl { declaration, .. } | ExportDecl::Default { declaration, .. },
            ) => &**declaration,
            other => other,
        };
        let lexical = match inner {
            Stmt::Var(d) => matches!(
                d.kind,
                crate::ast::VarDeclKind::Let | crate::ast::VarDeclKind::Const
            ),
            Stmt::Class(c) => c.id.is_some(),
            _ => false,
        };
        if lexical {
            tdz.extend(declared_names(inner));
        }
        if matches!(stmt, Stmt::Export(ExportDecl::Default { .. })) && decl_name(inner).is_none() {
            tdz.push(DEFAULT_LOCAL.to_string());
        }
    }
    ModuleStatic {
        entries,
        local_exports,
        has_tla: super::module_body_has_await(&program.body),
        vars,
        tdz,
    }
}

// --- encoding (little-endian; the bytes ride inside a checksummed unit) ---

struct W(Vec<u8>);

impl W {
    fn u8(&mut self, v: u8) {
        self.0.push(v);
    }
    fn u32(&mut self, v: usize) {
        self.0.extend_from_slice(&(v as u32).to_le_bytes());
    }
    fn str(&mut self, s: &str) {
        self.u32(s.len());
        self.0.extend_from_slice(s.as_bytes());
    }
    fn opt(&mut self, s: Option<&str>) {
        match s {
            Some(s) => {
                self.u8(1);
                self.str(s);
            }
            None => self.u8(0),
        }
    }
    fn strs(&mut self, v: &[String]) {
        self.u32(v.len());
        for s in v {
            self.str(s);
        }
    }
}

struct R<'a>(&'a [u8]);

impl R<'_> {
    fn take(&mut self, n: usize) -> Option<&[u8]> {
        if n > self.0.len() {
            return None;
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Some(a)
    }
    fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }
    fn u32(&mut self) -> Option<usize> {
        let b = self.take(4)?;
        Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize)
    }
    /// A count of items at least `min` bytes each, bounded by the input.
    fn count(&mut self, min: usize) -> Option<usize> {
        let n = self.u32()?;
        (n.saturating_mul(min) <= self.0.len()).then_some(n)
    }
    fn str(&mut self) -> Option<String> {
        let n = self.u32()?;
        String::from_utf8(self.take(n)?.to_vec()).ok()
    }
    fn opt(&mut self) -> Option<Option<String>> {
        match self.u8()? {
            0 => Some(None),
            1 => Some(Some(self.str()?)),
            _ => None,
        }
    }
    fn strs(&mut self) -> Option<Vec<String>> {
        let n = self.count(4)?;
        (0..n).map(|_| self.str()).collect()
    }
}

/// `st` as bytes (for [`decode`]).
pub(super) fn encode(st: &ModuleStatic) -> Vec<u8> {
    let mut w = W(Vec::new());
    w.u32(st.entries.len());
    for e in &st.entries {
        match e {
            StaticEntry::Import {
                spec,
                type_attr,
                deferred,
                binds,
            } => {
                w.u8(0);
                w.str(spec);
                w.opt(type_attr.as_deref());
                w.u8(u8::from(*deferred));
                w.u32(binds.len());
                for b in binds {
                    match b {
                        ImportBind::Default(l) => {
                            w.u8(0);
                            w.str(l);
                        }
                        ImportBind::Namespace(l) => {
                            w.u8(1);
                            w.str(l);
                        }
                        ImportBind::Named { imported, local } => {
                            w.u8(2);
                            w.str(imported);
                            w.str(local);
                        }
                        ImportBind::Source(l) => {
                            w.u8(3);
                            w.str(l);
                        }
                    }
                }
            }
            StaticEntry::ReexportNamed {
                spec,
                type_attr,
                pairs,
            } => {
                w.u8(1);
                w.str(spec);
                w.opt(type_attr.as_deref());
                w.u32(pairs.len());
                for (a, b) in pairs {
                    w.str(a);
                    w.str(b);
                }
            }
            StaticEntry::ExportAll {
                spec,
                type_attr,
                exported,
            } => {
                w.u8(2);
                w.str(spec);
                w.opt(type_attr.as_deref());
                w.opt(exported.as_deref());
            }
        }
    }
    w.u32(st.local_exports.len());
    for (a, b) in &st.local_exports {
        w.str(a);
        w.str(b);
    }
    w.u8(u8::from(st.has_tla));
    w.strs(&st.vars);
    w.strs(&st.tdz);
    w.0
}

/// The static records [`encode`] wrote, or `None` for bytes that are not
/// (the cache entry is then compiled afresh).
pub(super) fn decode(bytes: &[u8]) -> Option<ModuleStatic> {
    let mut r = R(bytes);
    let n = r.count(5)?;
    let mut entries = Vec::with_capacity(n);
    for _ in 0..n {
        let e = match r.u8()? {
            0 => {
                let spec = r.str()?;
                let type_attr = r.opt()?;
                let deferred = match r.u8()? {
                    0 => false,
                    1 => true,
                    _ => return None,
                };
                let m = r.count(5)?;
                let mut binds = Vec::with_capacity(m);
                for _ in 0..m {
                    binds.push(match r.u8()? {
                        0 => ImportBind::Default(r.str()?),
                        1 => ImportBind::Namespace(r.str()?),
                        2 => ImportBind::Named {
                            imported: r.str()?,
                            local: r.str()?,
                        },
                        3 => ImportBind::Source(r.str()?),
                        _ => return None,
                    });
                }
                StaticEntry::Import {
                    spec,
                    type_attr,
                    deferred,
                    binds,
                }
            }
            1 => {
                let spec = r.str()?;
                let type_attr = r.opt()?;
                let m = r.count(8)?;
                let mut pairs = Vec::with_capacity(m);
                for _ in 0..m {
                    pairs.push((r.str()?, r.str()?));
                }
                StaticEntry::ReexportNamed {
                    spec,
                    type_attr,
                    pairs,
                }
            }
            2 => StaticEntry::ExportAll {
                spec: r.str()?,
                type_attr: r.opt()?,
                exported: r.opt()?,
            },
            _ => return None,
        };
        entries.push(e);
    }
    let m = r.count(8)?;
    let mut local_exports = Vec::with_capacity(m);
    for _ in 0..m {
        local_exports.push((r.str()?, r.str()?));
    }
    let has_tla = match r.u8()? {
        0 => false,
        1 => true,
        _ => return None,
    };
    let vars = r.strs()?;
    let tdz = r.strs()?;
    r.0.is_empty().then_some(ModuleStatic {
        entries,
        local_exports,
        has_tla,
        vars,
        tdz,
    })
}
