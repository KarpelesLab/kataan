//! `require()` of an ES module (Node 22.12+'s `require(esm)`, ROADMAP §4.2):
//! the module's graph is loaded, linked and evaluated synchronously, from
//! inside the CommonJS loader's host call (`crate::host::cjs`), and the
//! namespace comes back as `module.exports`.
//!
//! A graph with top-level `await` cannot finish synchronously, so it is
//! refused before anything runs (`ERR_REQUIRE_ASYNC_MODULE`), even once
//! evaluated, as in Node 22. Else a module already in the module map but not
//! evaluated is being evaluated (or failed to): requiring it is a cycle
//! (`ERR_REQUIRE_CYCLE_MODULE`), as is a graph that imports a module being
//! evaluated or a CommonJS module still loading.
//! The evaluation itself is the ordinary `Evaluate()`, nested inside the one
//! that may be running: the graph it walks holds no module of the running
//! one's stack (that is the cycle check).

use super::{ExecError, Interp, ModuleHost, N_ERROR_BASE, NanBox, Status};
use alloc::collections::BTreeSet;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

/// The facade module `require()` returns the namespace of for an ES module
/// with a `default` export and no `__esModule` one (see
/// [`Interp::require_module`]); its one specifier names the module.
const FACADE_SOURCE: &str =
    "export * from \"m\";\nexport { default } from \"m\";\nexport const __esModule = true;\n";

/// Node's message for `ERR_REQUIRE_ASYNC_MODULE`.
const ASYNC_MESSAGE: &str = "require() cannot be used on an ESM graph with top-level await. Use import() instead. To see where the top-level await comes from, use --experimental-print-required-tla.";

/// The host the facade module resolves through: every specifier names the
/// module it wraps (already loaded).
struct FacadeHost<'a>(&'a str);

impl ModuleHost for FacadeHost<'_> {
    fn resolve(&self, _specifier: &str, _referrer: Option<&str>) -> Result<String, String> {
        Ok(self.0.to_string())
    }

    fn load(&self, key: &str) -> Result<String, String> {
        Err(alloc::format!("cannot load module {key}"))
    }
}

impl Interp {
    /// `require()` of the ES module `key` (a resolved path): loads, links and
    /// evaluates its graph now, and returns what the requiring module's
    /// `module.exports` becomes — the module's `"module.exports"` export
    /// when it has one; else, when it has a `default` export but no
    /// `__esModule` one, the namespace of a facade that adds `__esModule:
    /// true` (what transpiled code checks for); else its namespace.
    ///
    /// `parent` is the requiring module's filename (for the cycle error) and
    /// `loading` the CommonJS modules still loading.
    ///
    /// # Errors
    /// `ERR_REQUIRE_CYCLE_MODULE` / `ERR_REQUIRE_ASYNC_MODULE` (see the
    /// module docs), or the graph's parse, link or evaluation failure.
    pub fn require_module(
        &mut self,
        key: &str,
        parent: Option<&str>,
        loading: &[String],
    ) -> Result<NanBox, ExecError> {
        let state = self
            .modules
            .records
            .get(key)
            .map(|r| (r.status, r.eval_error.is_none()));
        // (A record that never linked is a load that failed: loaded again.)
        let fresh = matches!(state, None | Some((Status::New | Status::Loaded, _)));
        if fresh {
            let host = self.module_host();
            self.load_module(key, &*host, None)?;
            self.require_cycle_check(key, loading)?;
            self.link_module(key)?;
        }
        if self.graph_has_tla(key) {
            return Err(self.coded_error(ASYNC_MESSAGE, "ERR_REQUIRE_ASYNC_MODULE"));
        }
        if fresh {
            self.with_require_body_gc(|this| this.evaluate_module_now(key))?;
        } else if state != Some((Status::Evaluated, true)) {
            let mut m = alloc::format!("Cannot require() ES Module {key} in a cycle.");
            if let Some(p) = parent {
                m.push_str(&alloc::format!(" (from {p})"));
            }
            return Err(self.coded_error(&m, "ERR_REQUIRE_CYCLE_MODULE"));
        }
        let names = self.export_names(key, &mut BTreeSet::new())?;
        let has = |n: &str| names.iter().any(|x| x == n);
        if has("module.exports") {
            let ns = self.namespace_object(key)?;
            let h = crate::heap::Handle::from_raw(ns.as_handle().expect("a namespace"));
            return self.read_member(h, "module.exports");
        }
        if has("default") && !has("__esModule") {
            return self.require_facade(key);
        }
        self.namespace_object(key)
    }

    /// Node's cycle checks of the graph `require()` is about to evaluate
    /// (`key`'s, loaded): no module it will run imports a CommonJS module of
    /// `loading` or a module being evaluated.
    fn require_cycle_check(&mut self, key: &str, loading: &[String]) -> Result<(), ExecError> {
        let mut seen = BTreeSet::new();
        let mut todo = alloc::vec![key.to_string()];
        let mut found = None;
        'walk: while let Some(k) = todo.pop() {
            if !seen.insert(k.clone()) {
                continue;
            }
            let Some(r) = self.modules.records.get(&k) else {
                continue;
            };
            // (An evaluated module runs no more, nor does its graph.)
            if r.status == Status::Evaluated {
                continue;
            }
            for ((dep, _), spec) in r.requested.iter().zip(&r.request_specs) {
                let what = if loading.iter().any(|l| l == dep) {
                    Some("CommonJS Module")
                } else if matches!(
                    self.modules.records.get(dep).map(|d| d.status),
                    Some(Status::Evaluating | Status::EvaluatingAsync)
                ) {
                    Some("Module")
                } else {
                    None
                };
                if let Some(what) = what {
                    found = Some(alloc::format!(
                        "Cannot import {what} {spec} in a cycle. (from {k})"
                    ));
                    break 'walk;
                }
                todo.push(dep.clone());
            }
        }
        match found {
            Some(m) => Err(self.coded_error(&m, "ERR_REQUIRE_CYCLE_MODULE")),
            None => Ok(()),
        }
    }

    /// Whether a module of `key`'s graph (evaluated ones included) has
    /// top-level `await`.
    fn graph_has_tla(&self, key: &str) -> bool {
        let mut seen = BTreeSet::new();
        let mut todo: Vec<String> = alloc::vec![key.to_string()];
        while let Some(k) = todo.pop() {
            if !seen.insert(k.clone()) {
                continue;
            }
            if let Some(r) = self.modules.records.get(&k) {
                if r.has_tla {
                    return true;
                }
                todo.extend(r.requested.iter().map(|(d, _)| d.clone()));
            }
        }
        false
    }

    /// The namespace of the evaluated ES module `key` with `__esModule:
    /// true` added: of a facade module re-exporting it (made once).
    fn require_facade(&mut self, key: &str) -> Result<NanBox, ExecError> {
        let facade = alloc::format!("{key}\u{0}require");
        if !self.modules.records.contains_key(&facade) {
            let mut record = self.parse_module(&facade, FACADE_SOURCE, &FacadeHost(key))?;
            record.status = Status::Loaded;
            self.modules.vm_pending.push(facade.clone());
            self.modules.records.insert(facade.clone(), record);
            self.link_module(&facade)?;
            self.evaluate_module_now(&facade)?;
        }
        self.namespace_object(&facade)
    }

    /// Runs `f`, the evaluation a `require()` makes from inside its host
    /// call, its module bodies collecting when that call may (as a script
    /// the call runs does: `Interp::with_rooted_run`). The frames below hold
    /// no heap value across it but what the module graph roots itself.
    fn with_require_body_gc<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> R {
        self.with_rooted_run(&[], |this, collect| {
            if !collect {
                return f(this);
            }
            let outer = this.modules.body_gc.replace(this.call_serial);
            let r = f(this);
            this.modules.body_gc = outer;
            r
        })
    }

    /// An `Error` with Node's `code`.
    fn coded_error(&mut self, message: &str, code: &str) -> ExecError {
        let m = self.new_str(message);
        let e = self.make_error(N_ERROR_BASE, Some(m));
        if let Some(h) = e.as_handle() {
            let c = self.new_str(code);
            self.realm
                .set_property(crate::heap::Handle::from_raw(h), "code", c);
        }
        ExecError::Throw(e)
    }
}
