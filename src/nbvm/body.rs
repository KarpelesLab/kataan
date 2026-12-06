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
}

impl Body {
    /// A body to decode from `src` when first read.
    #[must_use]
    pub fn lazy(src: LazyBody) -> Self {
        Body {
            ops: OnceCell::new(),
            lazy: Some(Rc::new(src)),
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
            Some(src) => crate::bytecode::fault_in_body(src),
            None => Vec::new(),
        })
    }
}

impl From<Vec<Op>> for Body {
    fn from(ops: Vec<Op>) -> Self {
        Body {
            ops: OnceCell::from(ops),
            lazy: None,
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
