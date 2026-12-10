//! A function's instruction stream, possibly **faulted in on first use**
//! (`ROADMAP.md` §2.3, lazy per-function bodies).
//!
//! A compiled function owns its ops outright. A function loaded from a `KTBC`
//! artifact by [`crate::bytecode::deserialize_lazy`] starts with only a
//! reference into the artifact's (shared, immutable) bytes: the first time
//! anything reads the body — normally the first call — it is decoded and
//! verified, and the result is kept. A program whose functions are mostly
//! never called pays to decode only the ones it runs, and every runtime that
//! loads the same artifact reads one copy of its bytes (see
//! [`crate::artifact::SharedBytes`]).
//!
//! [`Body`] dereferences to the `Vec<Op>` the rest of the engine reads, so
//! nothing outside the loader can tell the two apart.

use super::Op;
use alloc::rc::Rc;
use alloc::vec::Vec;
use core::cell::OnceCell;

/// Where a not-yet-decoded body lives: a byte range of a shared artifact, and
/// what decoding and verifying it needs from its function's header.
#[derive(Debug)]
pub struct LazyBody {
    /// The artifact (envelope included).
    pub(crate) bytes: crate::artifact::SharedBytes,
    /// The body's byte range within `bytes`.
    pub(crate) start: usize,
    /// End of the range (exclusive).
    pub(crate) end: usize,
    /// The op count its header declares.
    pub(crate) n_ops: usize,
    /// The artifact's byte order.
    pub(crate) order: crate::artifact::ByteOrder,
    /// Its function's register-file size (for the verifier).
    pub(crate) n_regs: usize,
    /// Its function's parameters, captures and `this` (for
    /// [`super::suspend_live::annotate`]).
    pub(crate) n_inputs: usize,
    /// Functions in the artifact (for the verifier).
    pub(crate) num_funcs: usize,
    /// Its function's index (for errors).
    pub(crate) func: u32,
    /// Whether its function is a generator (may hold `yield`).
    pub(crate) is_generator: bool,
    /// Whether its function is async (may hold `await`).
    pub(crate) is_async: bool,
}

/// A function's ops: owned, or decoded from an artifact on first access.
#[derive(Clone, Default)]
pub struct Body {
    ops: OnceCell<Vec<Op>>,
    lazy: Option<Rc<LazyBody>>,
    /// A relocation still to apply to a lazy body when it is decoded.
    reloc: Option<Reloc>,
}

/// Moves a compilation unit's code from one function-table position to
/// another (`ROADMAP.md` §2.3, relocatable artifacts): what lets an artifact
/// load into a runtime whatever its table held before.
///
/// A unit's code names three position-dependent things, all rewritten here:
///
/// - **function ids** (`Call`, `LoadFunc`, `MakeClosure`, `CallCtor`,
///   `TailCall`): `id - from + to`;
/// - **tagged-template sites**, whose ids mix in the unit's first function id
///   (`template_unit_mix`): the `from` mix is swapped for the `to` one;
/// - optionally a **module index** ([`ModuleMap`]): a module's environment
///   names and its `import.meta` / `import()` referrer.
///
/// An artifact stores its unit relativized (`from` = its base, `to` = 0, the
/// module index 0), and the loader relocates it to where it joins the table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reloc {
    /// The unit's first function id in the code as it stands.
    pub from: u32,
    /// The id it takes after the relocation.
    pub to: u32,
    /// A module-index rewrite, if any.
    pub module: Option<ModuleMap>,
}

/// The module part of a [`Reloc`]: `import.meta` / `import()` ops naming
/// referrer `from` name `to` instead, and — with `names` — module-environment
/// names of module `from` (`"\u{1}<from>:x"`) name module `to`'s.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ModuleMap {
    /// The index in the code as it stands.
    pub from: u32,
    /// The index after the relocation.
    pub to: u32,
    /// Whether environment names carry the index (module code) or not
    /// (script and `Function` code, whose `import()` names a referrer).
    pub names: bool,
}

impl Reloc {
    /// Whether applying it changes nothing.
    #[must_use]
    pub fn is_identity(&self) -> bool {
        self.from == self.to && self.module.is_none_or(|m| m.from == m.to)
    }

    /// `self` then `next` as one relocation, when they chain.
    fn then(self, next: Reloc) -> Option<Reloc> {
        if self.to != next.from {
            return None;
        }
        let module = match (self.module, next.module) {
            (m, None) | (None, m) => m,
            (Some(a), Some(b)) if a.to == b.from && a.names == b.names => Some(ModuleMap {
                from: a.from,
                to: b.to,
                names: a.names,
            }),
            _ => return None,
        };
        Some(Reloc {
            from: self.from,
            to: next.to,
            module,
        })
    }

    /// Rewrites `ops` (see the type docs).
    pub fn apply(&self, ops: &mut [Op]) {
        if self.is_identity() {
            return;
        }
        let shift = |f: &mut u32| *f = f.wrapping_sub(self.from).wrapping_add(self.to);
        let sites = super::template_unit_mix(self.from) ^ super::template_unit_mix(self.to);
        let module = self.module.filter(|m| m.from != m.to);
        // A module-environment name is `"\u{1}<module>:<name>"` (see
        // `nbvm::vm_module`).
        let rename = |name: &mut alloc::string::String, m: &ModuleMap| {
            let Some((idx, plain)) = name.strip_prefix('\u{1}').and_then(|r| r.split_once(':'))
            else {
                return;
            };
            if idx.parse::<u32>() == Ok(m.from) {
                *name = alloc::format!("\u{1}{}:{plain}", m.to);
            }
        };
        for op in ops {
            match op {
                Op::Call { func, .. }
                | Op::LoadFunc { func, .. }
                | Op::MakeClosure { func, .. }
                | Op::TailCall { func, .. }
                | Op::CallCtor { ctor: func, .. } => shift(func),
                Op::TemplateObject { site, .. } => *site ^= sites,
                Op::ImportMeta { module: idx, .. } | Op::DynImport { module: idx, .. } => {
                    if let Some(m) = module
                        && *idx == m.from
                    {
                        *idx = m.to;
                    }
                }
                Op::LoadGlobal { name, .. }
                | Op::TypeofGlobal { name, .. }
                | Op::StoreGlobal { name, .. }
                | Op::GlobalExists { name, .. }
                | Op::DeleteGlobal { name, .. }
                | Op::InitGlobal { name, .. }
                | Op::Env { name, .. } => {
                    if let Some(m) = module.filter(|m| m.names) {
                        rename(name, &m);
                    }
                }
                _ => {}
            }
        }
    }
}

impl Body {
    /// A body to decode from `src` when first read.
    #[must_use]
    pub fn lazy(src: LazyBody) -> Self {
        Body {
            ops: OnceCell::new(),
            lazy: Some(Rc::new(src)),
            reloc: None,
        }
    }

    /// Relocates the body (see [`Reloc`]): at once when it is decoded, else
    /// when it is first read — a lazily loaded body stays undecoded.
    pub fn relocate(&mut self, r: Reloc) {
        if r.is_identity() {
            return;
        }
        if let Some(ops) = self.ops.get_mut() {
            r.apply(ops);
            return;
        }
        if self.lazy.is_none() {
            return;
        }
        match self.reloc {
            None => self.reloc = Some(r),
            Some(prev) => match prev.then(r) {
                Some(both) => self.reloc = Some(both),
                None => {
                    self.force();
                    if let Some(ops) = self.ops.get_mut() {
                        r.apply(ops);
                    }
                }
            },
        }
    }

    /// Whether the ops are materialized (always, for a compiled function).
    #[must_use]
    pub fn is_loaded(&self) -> bool {
        self.ops.get().is_some()
    }

    /// The op count, without faulting a lazy body in.
    #[must_use]
    pub fn len_hint(&self) -> usize {
        match (self.ops.get(), &self.lazy) {
            (Some(ops), _) => ops.len(),
            (None, Some(l)) => l.n_ops,
            (None, None) => 0,
        }
    }

    /// The shared artifact bytes a lazy body reads from (`None` once owned
    /// outright or for a compiled function) — what tells two runtimes that
    /// loaded the same artifact apart from two that copied it.
    #[must_use]
    pub fn backing(&self) -> Option<&crate::artifact::SharedBytes> {
        self.lazy.as_ref().map(|l| &l.bytes)
    }

    fn force(&self) -> &Vec<Op> {
        self.ops.get_or_init(|| match &self.lazy {
            Some(src) => {
                let mut ops = crate::bytecode::fault_in_body(src);
                if let Some(r) = self.reloc {
                    r.apply(&mut ops);
                }
                ops
            }
            None => Vec::new(),
        })
    }
}

impl From<Vec<Op>> for Body {
    fn from(ops: Vec<Op>) -> Self {
        Body {
            ops: OnceCell::from(ops),
            lazy: None,
            reloc: None,
        }
    }
}

impl core::ops::Deref for Body {
    type Target = Vec<Op>;
    #[inline]
    fn deref(&self) -> &Vec<Op> {
        match self.ops.get() {
            Some(ops) => ops,
            None => self.force(),
        }
    }
}

impl core::ops::DerefMut for Body {
    fn deref_mut(&mut self) -> &mut Vec<Op> {
        self.force();
        // Owned from here on: an edit must not be undone by a re-decode.
        self.lazy = None;
        self.ops.get_mut().expect("forced above")
    }
}

impl<'a> IntoIterator for &'a Body {
    type Item = &'a Op;
    type IntoIter = core::slice::Iter<'a, Op>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl<'a> IntoIterator for &'a mut Body {
    type Item = &'a mut Op;
    type IntoIter = core::slice::IterMut<'a, Op>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter_mut()
    }
}

impl core::fmt::Debug for Body {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self.ops.get() {
            Some(ops) => ops.fmt(f),
            None => write!(f, "<lazy body: {} ops>", self.len_hint()),
        }
    }
}
