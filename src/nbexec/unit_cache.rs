//! `Function` bodies through the **code cache** (`ROADMAP.md` §2.3 / §4.6):
//! the CommonJS loader compiles each module's wrapper with
//! [`Ctx::compile_function_with_referrer`](super::Ctx::compile_function_with_referrer),
//! and with a code cache set (`Interp::set_code_cache`) that goes through
//! here — the wrapper's text looked up in the cache, compiled (and filed)
//! only on a miss.
//!
//! A hit skips the three parses CreateDynamicFunction does (parameters, body,
//! whole: an entry exists only for text that passed them) and the compile.
//! Hit or miss, the function is built from a [`CompiledUnit`] of kind
//! [`UnitKind::Function`] the same way: the unit relocated to the end of the
//! function table and to the wrapper's `import()` referrer, stamped with the
//! module's path for stack traces, its closure-creating code run in the
//! global environment, and the result finished as the `Function` constructor
//! finishes its function (`[[SourceText]]`, `name` / `length`).

use super::{DYN_FN_MARKER, ExecError, Interp, NanBox, has_use_strict, vm_to_exec};
use crate::artifact::cache::CodeCache;
use crate::artifact::script::{CompiledUnit, UnitKind, check_relocatable};
use crate::ast::{Expr, Stmt};
use crate::heap::Handle;
use alloc::string::String;
use alloc::vec::Vec;

impl Interp {
    /// Runs the Script `source` (a host's own prelude) as [`run`](Self::run)
    /// would, through the code cache when one is set: the cached compile on a
    /// hit, else a fresh one, filed for the next run. `None` without a cache,
    /// or for source the cache cannot serve (it does not parse or compile:
    /// the caller's ordinary path reports that). The run collects when
    /// `collect` (see `Interp::with_rooted_run`).
    #[cfg_attr(not(feature = "host"), allow(dead_code))]
    pub(crate) fn run_script_cached(
        &mut self,
        source: &str,
        collect: bool,
    ) -> Option<Result<NanBox, ExecError>> {
        let cache = self.modules.code_cache.clone()?;
        let unit = match cache.get(UnitKind::Script, source) {
            Some(unit) => unit,
            None => {
                let program = crate::parser::Parser::parse_program(source).ok()?;
                let unit = crate::artifact::script::compile(&program, 0).ok()?;
                cache.put(UnitKind::Script, source, &unit);
                unit
            }
        };
        Some(self.run_compiled_with(unit, collect))
    }

    /// `Function(...params, body)` built through `cache` (see the module
    /// docs), its `import()` resolving against referrer `referrer`. `None`
    /// when the cache cannot serve it — text that does not parse or compile —
    /// so the caller takes the ordinary path, which reports the error.
    pub(super) fn cached_dynamic_function(
        &mut self,
        cache: &dyn CodeCache,
        params: &[&str],
        body: &str,
        referrer: u32,
    ) -> Option<Result<NanBox, ExecError>> {
        // CreateDynamicFunction's assembled source text.
        let params = params.join(",");
        let mut text = String::with_capacity(body.len() + params.len() + 32);
        text.push_str("(function anonymous(");
        text.push_str(&params);
        text.push_str("\n) {\n");
        text.push_str(body);
        text.push_str("\n})");
        let unit = match cache.get(UnitKind::Function, &text) {
            Some(unit) => unit,
            None => {
                let unit = self.compile_function_unit(&params, body, &text)?;
                cache.put(UnitKind::Function, &text, &unit);
                unit
            }
        };
        Some(self.install_function_unit(unit, &text, referrer))
    }

    /// The `Function` body `body` with parameters `params` (assembled into
    /// `text`) compiled relative (its first function id 0), after the parses
    /// CreateDynamicFunction requires; `None` if any fails or the compiler
    /// refuses the code.
    fn compile_function_unit(
        &mut self,
        params: &str,
        body: &str,
        text: &str,
    ) -> Option<CompiledUnit> {
        let params_only = alloc::format!("(function anonymous({params}\n) {{\n\n}})");
        self.parse_eval_program(
            params_only.as_bytes(),
            false,
            false,
            false,
            false,
            &[],
            false,
        )
        .ok()?;
        let body_only = alloc::format!("(function anonymous(\n) {{\n{body}\n}})");
        self.parse_eval_program(body_only.as_bytes(), false, false, false, false, &[], false)
            .ok()?;
        let program = self
            .parse_eval_program(text.as_bytes(), false, false, false, false, &[], false)
            .ok()?;
        let func = program.body.iter().find_map(|s| match s {
            Stmt::Expr { expression, .. } => match &**expression {
                Expr::Function(f) => Some(f),
                _ => None,
            },
            _ => None,
        })?;
        let strict = has_use_strict(&func.body);
        let length = func
            .params
            .iter()
            .take_while(|p| !p.rest && p.default.is_none())
            .count() as u32;
        let mut tail = crate::nbvm::ProtoVec::after(0);
        let proto = crate::nbvm::compile_eval_code(
            program,
            &mut tail,
            strict,
            crate::nbvm::EVAL_DYN_FN,
            &[],
        )
        .ok()?;
        let mut protos = tail.into_tail();
        protos.push(proto);
        check_relocatable(&protos, 0).ok()?;
        Some(CompiledUnit {
            kind: UnitKind::Function,
            base: 0,
            main: (protos.len() - 1) as u32,
            aux: u32::from(strict) | (length << 1),
            protos,
            decls: super::ScriptDecls::default(),
            extra: Vec::new(),
        })
    }

    /// Builds the function of the `Function` unit `unit` (assembled source
    /// `text`) in the global environment, its `import()` resolving against
    /// referrer `referrer`.
    fn install_function_unit(
        &mut self,
        mut unit: CompiledUnit,
        text: &str,
        referrer: u32,
    ) -> Result<NanBox, ExecError> {
        let table = self.vm_newest_table().unwrap_or_default();
        unit.relocate(
            table.len() as u32,
            Some(crate::nbvm::body::ModuleMap {
                from: crate::nbvm::SCRIPT_REFERRER,
                to: referrer,
                names: false,
            }),
        );
        // A CommonJS module body: its file, two wrapper lines before its own
        // first line (as `vm_eval_proto` stamps a fresh compile).
        let origin = alloc::rc::Rc::new(crate::nbvm::srcpos::ScriptOrigin {
            name: String::from(self.vm_referrer_key(referrer).unwrap_or_default()),
            line_offset: 2,
            kind: crate::nbvm::srcpos::OriginKind::CommonJs,
            eval_origin: None,
        });
        for p in &mut unit.protos {
            p.origin = Some(origin.clone());
        }
        let strict = unit.aux & 1 != 0;
        let length = unit.aux >> 1;
        let main = unit.main as usize;
        let mut protos = unit.protos;
        if main + 1 != protos.len() {
            return Err(ExecError::Unsupported("a malformed Function unit"));
        }
        let Some(proto) = protos.pop() else {
            return Err(ExecError::Unsupported("a malformed Function unit"));
        };
        if !protos.is_empty() {
            self.install_vm_table(table.extended(protos));
        }
        let table = self.vm_newest_table().unwrap_or(table);
        // As `vm_dynamic_function`: run in the global environment of the
        // current realm, sloppy unless the body says otherwise.
        let saved_scope = core::mem::replace(&mut self.current, self.global_scope.clone());
        let saved_strict = core::mem::replace(&mut self.strict, strict);
        let realm = self.cur_realm;
        let (g, this) = match realm.and_then(|i| self.created_realms.get(i)) {
            Some(r) => (r.global_scope.clone(), r.global_this),
            None => (self.global_scope.clone(), self.global_this),
        };
        let env = self.env_value(g);
        let caps = [env, env, this];
        let guard = self.enter_realm(realm);
        let r = crate::nbvm::run_eval_code(self, &table, &proto, &caps, false).map_err(vm_to_exec);
        self.leave_realm(guard);
        self.strict = saved_strict;
        self.current = saved_scope;
        let f = r?;
        // As `build_function_constructor_kw` finishes its function.
        if let Some(h) = f.as_handle().map(Handle::from_raw) {
            if let Some(src) = text.strip_prefix('(').and_then(|t| t.strip_suffix(')')) {
                self.realm.set_fn_source(h, alloc::rc::Rc::from(src));
            }
            self.realm
                .set_hidden_property(h, DYN_FN_MARKER, NanBox::boolean(true));
            self.install_fn_name_length(h, "anonymous", length);
        }
        Ok(f)
    }
}
