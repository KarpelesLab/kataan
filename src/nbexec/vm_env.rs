//! The host side of the bytecode VM's dynamic scoping (`ROADMAP.md` §2.0).
//!
//! A VM function containing a direct `eval` or a `with` statement keeps its
//! bindings in interpreter [`Scope`]s, held by the VM as `Cell::Env` values, so
//! eval code and object environments resolve names through the same
//! environments. Each request runs with `current` (and `strict`) switched to
//! the VM's environment for its duration.

use super::*;
use crate::nbvm::{
    ENV_INIT_CONST, ENV_INIT_LET, ENV_INIT_MARK_CONST, ENV_INIT_SOFT_CONST, ENV_INIT_TDZ,
    ENV_INIT_TDZ_LEXICAL, ENV_INIT_VAR, ENV_INIT_VAR_SET, EnvReq,
};

impl Interp {
    /// A VM-held environment value for `scope`.
    pub(crate) fn env_value(&mut self, scope: Scope) -> NanBox {
        // An environment of a created realm keeps that realm alive (see
        // `gc`: code reaching it resolves the realm from its scope chain).
        let realm = if self.created_realms.is_empty() {
            None
        } else {
            self.realm_of_scope(&scope)
        };
        let h = self.realm.new_env(scope);
        if let Some(idx) = realm {
            self.env_realm.insert(h.to_raw(), idx);
        }
        NanBox::handle(h.to_raw())
    }

    /// The scope an environment value holds.
    fn env_scope(&self, v: NanBox) -> Result<Scope, ExecError> {
        v.as_handle()
            .and_then(|raw| self.realm.env_at(Handle::from_raw(raw)))
            .ok_or(ExecError::Unsupported("not a VM environment"))
    }

    fn not_defined(&mut self, name: &str) -> ExecError {
        let m = self.new_str(&alloc::format!("{name} is not defined"));
        ExecError::Throw(self.make_error(N_REFERENCE_ERROR, Some(m)))
    }

    fn uninitialized(&mut self, name: &str) -> ExecError {
        let m = self.new_str(&alloc::format!(
            "Cannot access '{name}' before initialization"
        ));
        ExecError::Throw(self.make_error(N_REFERENCE_ERROR, Some(m)))
    }

    /// The live binding `name` resolves to from the current scope when it is an
    /// import of the enclosing module (a local of a function or block shadows it).
    #[cfg(all(feature = "module", feature = "std"))]
    pub(crate) fn visible_import(&self, name: &str) -> Option<(Scope, String)> {
        let found = self.module_imports.get(name)?;
        self.current
            .reaches_module_import(name)
            .then(|| found.clone())
    }

    fn const_assign(&mut self) -> ExecError {
        let m = self.new_str("Assignment to constant variable.");
        ExecError::Throw(self.make_error(N_TYPE_ERROR, Some(m)))
    }

    /// Serves one [`EnvReq`].
    pub(crate) fn vm_env_op(&mut self, req: EnvReq<'_>) -> Result<(NanBox, NanBox), ExecError> {
        let undef = NanBox::undefined();
        match req {
            EnvReq::Root { name } => {
                #[cfg(all(feature = "module", feature = "std"))]
                if let Some((m, _)) = crate::nbvm::split_module_name(name) {
                    let s = self.vm_module_scope(m)?;
                    return Ok((self.env_value(s), undef));
                }
                let _ = name;
                let g = self.global_scope.clone();
                Ok((self.env_value(g), undef))
            }
            EnvReq::Child { parent, catch } => {
                let p = self.env_scope(parent)?;
                let c = if catch { p.child_catch() } else { p.child() };
                Ok((self.env_value(c), undef))
            }
            EnvReq::With { parent, obj } => {
                let p = self.env_scope(parent)?;
                if matches!(obj.unpack(), Unpacked::Undefined | Unpacked::Null) {
                    return Err(self.type_error("Cannot convert undefined or null to object"));
                }
                let o = self.coerce_to_object(obj);
                let c = p.child_with(o);
                Ok((self.env_value(c), undef))
            }
            EnvReq::Clone { src } => {
                let s = self.env_scope(src)?;
                let c = match s.parent() {
                    Some(p) => p.child(),
                    None => Scope::root(),
                };
                for (name, value, is_const) in s.local_bindings() {
                    if is_const {
                        c.declare_const(&name, value);
                    } else {
                        c.declare(&name, value);
                    }
                }
                Ok((self.env_value(c), undef))
            }
            EnvReq::Seed { src, names } => {
                let s = self.env_scope(src)?;
                let c = s.child();
                let wanted: Vec<&str> = names.split('\n').filter(|n| !n.is_empty()).collect();
                for (name, value, is_const) in s.local_bindings() {
                    if !wanted.contains(&name.as_str()) {
                        continue;
                    }
                    if is_const {
                        c.declare_const(&name, value);
                    } else {
                        c.declare(&name, value);
                    }
                }
                Ok((self.env_value(c), undef))
            }
            EnvReq::Init {
                env,
                name,
                value,
                mode,
            } => {
                let s = self.env_scope(env)?;
                match mode {
                    ENV_INIT_LET => s.declare(name, value),
                    ENV_INIT_CONST => s.declare_const(name, value),
                    ENV_INIT_TDZ => s.declare(name, NanBox::tdz()),
                    ENV_INIT_TDZ_LEXICAL => {
                        s.declare(name, NanBox::tdz());
                        s.mark_lexical(name);
                    }
                    ENV_INIT_VAR => {
                        if !s.has_local(name) {
                            s.declare(name, undef);
                        }
                    }
                    ENV_INIT_SOFT_CONST => s.declare_soft_const(name, value),
                    ENV_INIT_MARK_CONST => s.mark_const(name),
                    ENV_INIT_VAR_SET => self.annexb_set_var(&s, name, value)?,
                    _ => return Err(ExecError::Unsupported("environment init mode")),
                }
                Ok((undef, undef))
            }
            EnvReq::Load { env, name, strict } => {
                let s = self.env_scope(env)?;
                self.in_env(s, strict, |this| this.read_ident_ref(name))
                    .map(|v| (v, undef))
            }
            EnvReq::Store {
                env,
                name,
                value,
                strict,
            } => {
                let s = self.env_scope(env)?;
                self.in_env(s, strict, |this| this.assign_to_name(name, value))?;
                Ok((undef, undef))
            }
            EnvReq::Typeof { env, name } => {
                let s = self.env_scope(env)?;
                let t = self.in_env(s, false, |this| {
                    // The reference is resolved once: a `with` object that
                    // answers HasBinding is read through directly, so its
                    // `has` trap / `@@unscopables` getter run only once.
                    if let Some(h) = this.with_binding_result(name)? {
                        let v = this.with_binding_value(h, name)?;
                        return this.unary(UnaryOp::Typeof, v);
                    }
                    #[cfg(all(feature = "module", feature = "std"))]
                    if this.visible_import(name).is_some() {
                        let v = this.read_ident_lexical(name)?;
                        return this.unary(UnaryOp::Typeof, v);
                    }
                    if this.current.get(name).is_none()
                        && !matches!(name, "undefined" | "NaN" | "Infinity")
                        && !this.global_object_provides(name)
                    {
                        return Ok(this.new_str("undefined"));
                    }
                    let v = this.read_ident_lexical(name)?;
                    this.unary(UnaryOp::Typeof, v)
                })?;
                Ok((t, undef))
            }
            EnvReq::Delete { env, name } => {
                let s = self.env_scope(env)?;
                let (r, _) = self.in_env(s, false, |this| Ok(this.delete_identifier(name)))?;
                Ok((NanBox::boolean(r), undef))
            }
            EnvReq::Callee { env, name, strict } => {
                let s = self.env_scope(env)?;
                self.in_env(s, strict, |this| {
                    if let Some(h) = this.with_binding_result(name)? {
                        let f = if this.has_property_proxied(h, name)? {
                            this.read_member(h, name)?
                        } else if this.strict {
                            return Err(this.not_defined(name));
                        } else {
                            NanBox::undefined()
                        };
                        return Ok((f, NanBox::handle(h.to_raw())));
                    }
                    Ok((this.read_ident_lexical(name)?, NanBox::undefined()))
                })
            }
            EnvReq::Ref { env, name, strict } => {
                let s = self.env_scope(env)?;
                self.in_env(s, strict, |this| {
                    if this.in_with_scope()
                        && let Some(h) = this.with_binding_result(name)?
                    {
                        return Ok((NanBox::handle(h.to_raw()), NanBox::undefined()));
                    }
                    // An import is immutable and outlives this reference: not
                    // a frame to write to (`ref_put` throws, `ref_get` reads it).
                    #[cfg(all(feature = "module", feature = "std"))]
                    if this.visible_import(name).is_some() {
                        return Ok((NanBox::number(0.0), NanBox::undefined()));
                    }
                    if let Some(fr) = this.current.owner_frame(name) {
                        return Ok((this.env_value(fr), NanBox::undefined()));
                    }
                    // Unresolvable: remember whether the global object had the
                    // property when the reference was resolved.
                    let own = this
                        .global_this
                        .as_handle()
                        .map(Handle::from_raw)
                        .is_some_and(|g| this.realm.has_own(g, name));
                    Ok((
                        NanBox::number(f64::from(u8::from(own))),
                        NanBox::undefined(),
                    ))
                })
            }
            EnvReq::RefGet {
                env,
                reference,
                name,
                strict,
            } => {
                let s = self.env_scope(env)?;
                self.in_env(s, strict, |this| this.ref_get(reference, name))
                    .map(|v| (v, undef))
            }
            EnvReq::RefPut {
                env,
                reference,
                name,
                value,
                strict,
            } => {
                let s = self.env_scope(env)?;
                self.in_env(s, strict, |this| this.ref_put(reference, name, value))?;
                Ok((undef, undef))
            }
            EnvReq::Eval {
                env,
                var_env,
                callee,
                this_call,
                args,
                strict,
                this,
                new_target,
                new_target_in_scope,
                param_names,
                home,
                field_init,
                private_names,
                private_keys,
                derived,
            } => {
                let is_eval = callee.as_handle().map(Handle::from_raw).is_some_and(|h| {
                    self.realm.native_at(h) == Some(N_EVAL)
                        && self.get_function_realm(h) == self.cur_realm
                });
                if !is_eval {
                    return self
                        .call_with_this(callee, this_call, args)
                        .map(|v| (v, undef));
                }
                let arg0 = args.first().copied().unwrap_or(undef);
                let Some(source) = arg0
                    .as_handle()
                    .and_then(|raw| self.realm.string_bytes(Handle::from_raw(raw)))
                else {
                    return Ok((arg0, undef));
                };
                let lex = self.env_scope(env)?;
                let var = self.env_scope(var_env)?;
                let realm_guard = self.enter_scope_realm(&lex);
                #[cfg(all(feature = "module", feature = "std"))]
                let saved_imports = lex
                    .module_imports()
                    .map(|mi| core::mem::replace(&mut self.module_imports, mi));
                let saved_current = core::mem::replace(&mut self.current, lex);
                let saved_var = core::mem::replace(&mut self.var_scope, var);
                let saved_strict = core::mem::replace(&mut self.strict, strict);
                // The interpreter's `this` for the eval: in a derived
                // constructor, the this-cell's current value.
                let this = match derived.and_then(|(c, _)| c.as_handle()) {
                    Some(h) => self
                        .realm
                        .array_elements(Handle::from_raw(h))
                        .and_then(|e| e.first().copied())
                        .unwrap_or(NanBox::tdz()),
                    None => this,
                };
                let saved_this = core::mem::replace(&mut self.this_val, this);
                let saved_nt = core::mem::replace(&mut self.new_target, new_target);
                let saved_nt_scope =
                    core::mem::replace(&mut self.new_target_in_scope, new_target_in_scope);
                let saved_sc_scope =
                    core::mem::replace(&mut self.super_call_in_scope, derived.is_some());
                let saved_derived = core::mem::replace(&mut self.vm_eval_derived, derived);
                let saved_home_object = core::mem::replace(
                    &mut self.current_home_object,
                    home.and_then(|h| h.as_handle()).map(Handle::from_raw),
                );
                let saved_field_init =
                    core::mem::replace(&mut self.in_field_initializer, field_init);
                let saved_vm_home = core::mem::replace(&mut self.vm_eval_home, home);
                let privates: Vec<(String, NanBox)> = private_names
                    .iter()
                    .zip(private_keys)
                    .map(|(n, k)| (String::from(*n), *k))
                    .collect();
                let saved_privates = core::mem::replace(&mut self.vm_eval_privates, privates);
                let saved_param_names = core::mem::replace(
                    &mut self.eval_param_names,
                    param_names.map(|ns| ns.iter().map(|n| String::from(*n)).collect()),
                );
                let r = self.eval_string(&source, true);
                self.current = saved_current;
                self.var_scope = saved_var;
                self.strict = saved_strict;
                self.this_val = saved_this;
                self.new_target = saved_nt;
                self.new_target_in_scope = saved_nt_scope;
                self.super_call_in_scope = saved_sc_scope;
                self.current_home_object = saved_home_object;
                self.in_field_initializer = saved_field_init;
                self.vm_eval_home = saved_vm_home;
                self.vm_eval_privates = saved_privates;
                self.vm_eval_derived = saved_derived;
                self.eval_param_names = saved_param_names;
                #[cfg(all(feature = "module", feature = "std"))]
                if let Some(mi) = saved_imports {
                    self.module_imports = mi;
                }
                if let Some(g) = realm_guard {
                    self.leave_realm(g);
                }
                r.map(|v| (v, undef))
            }
            EnvReq::DeclFn {
                var_env,
                name,
                value,
                script,
            } => {
                let vs = self.env_scope(var_env)?;
                self.bind_eval_function(&vs, name, value, !script);
                Ok((undef, undef))
            }
            EnvReq::IsEval { callee } => {
                let is_eval = callee.as_handle().map(Handle::from_raw).is_some_and(|h| {
                    self.realm.native_at(h) == Some(N_EVAL)
                        && self.get_function_realm(h) == self.cur_realm
                });
                Ok((NanBox::boolean(is_eval), undef))
            }
            EnvReq::MapArgs {
                args_obj,
                env,
                names,
            } => {
                let s = self.env_scope(env)?;
                let Some(obj) = args_obj.as_handle().map(Handle::from_raw) else {
                    return Ok((undef, undef));
                };
                let argc = self
                    .realm
                    .get_property(obj, "length")
                    .and_then(|l| l.as_number())
                    .unwrap_or(0.0) as usize;
                let bound = argc.min(names.len());
                let mut slots = alloc::collections::BTreeMap::new();
                for i in 0..bound {
                    if !names[i + 1..].contains(&names[i]) {
                        slots.insert(i, String::from(names[i]));
                    }
                }
                if !slots.is_empty() {
                    self.arg_maps
                        .insert(obj.to_raw(), ArgMap { scope: s, slots });
                }
                Ok((undef, undef))
            }
        }
    }

    /// The newest function table of the VM run this interpreter hosts: the
    /// running one, or the one eval code extended from it.
    /// (Every table of one interpreter is a prefix of the next: eval code and
    /// dynamically imported modules only ever append to the longest.)
    pub(crate) fn vm_newest_table(&self) -> Option<crate::nbvm::FnTable> {
        let mut best = self.vm_table.clone();
        let mut consider = |t: crate::nbvm::FnTable| {
            if best.as_ref().is_none_or(|b| t.len() > b.len()) {
                best = Some(t);
            }
        };
        if let Some(ext) = &self.vm_ext_table {
            consider(ext.clone());
        }
        #[cfg(all(feature = "module", feature = "std"))]
        if let Some(m) = self.module_vm_table() {
            consider(m);
        }
        best
    }

    /// Eval code `program` (a direct or indirect eval's, or a `$262.evalScript`
    /// script's when `script`) compiled to and run on the VM, when this
    /// interpreter hosts a VM run — with the eval's environments already set up
    /// (`current` its lexical, `eval_var_scope`/`current` its variable one) and
    /// `new_target` the `new.target` in scope, if any.
    ///
    /// # Errors
    /// The code's own throw, or [`ExecError::Unsupported`] when the bytecode
    /// compiler refuses it.
    pub(crate) fn vm_eval_program(
        &mut self,
        program: &'static Program,
        strict: bool,
        new_target: Option<NanBox>,
        script: bool,
    ) -> Result<NanBox, ExecError> {
        let mut flags = 0u8;
        if script {
            flags |= crate::nbvm::EVAL_SCRIPT;
        }
        if new_target.is_some() {
            flags |= crate::nbvm::EVAL_NEW_TARGET;
        }
        let home = self.vm_eval_home.filter(|_| !script);
        if home.is_some() {
            flags |= crate::nbvm::EVAL_HOME;
        }
        if self.in_field_initializer && !script {
            flags |= crate::nbvm::EVAL_FIELD_INIT;
        }
        let privates: Vec<(String, NanBox)> = if script {
            Vec::new()
        } else {
            self.vm_eval_privates.clone()
        };
        let names: Vec<&str> = privates.iter().map(|(n, _)| n.as_str()).collect();
        let derived = self.vm_eval_derived.filter(|_| !script);
        if derived.is_some() {
            flags |= crate::nbvm::EVAL_DERIVED;
        }
        let (table, proto) = self.vm_eval_proto(program, strict, flags, &names)?;
        // EvalDeclarationInstantiation's bindings (the VM code instantiates the
        // function declarations itself).
        let saved_epoch = self.eval_site_epoch;
        self.eval_site_counter += 1;
        self.eval_site_epoch = self.eval_site_counter;
        // A Script's GlobalDeclarationInstantiation checks.
        let checked = if self.script_eval_globals && self.var_scope.ptr_eq(&self.global_scope) {
            self.global_declaration_checks(program)
        } else {
            Ok(())
        };
        self.hoist_skip_fns = true;
        let hoisted = checked.and_then(|()| self.declaration_instantiation(&program.body, true));
        self.hoist_skip_fns = false;
        let result = hoisted.and_then(|()| {
            let lex = self.env_value(self.current.clone());
            let var = self.env_value(self.var_scope.clone());
            let this_cap = derived.map_or(self.this_val, |(cell, _)| cell);
            let mut caps = alloc::vec![lex, var, this_cap];
            caps.extend(new_target);
            caps.extend(home);
            if flags & crate::nbvm::EVAL_FIELD_INIT != 0 {
                caps.push(NanBox::boolean(true));
            }
            caps.extend(privates.iter().map(|(_, k)| *k));
            caps.extend(derived.map(|(_, ctor)| ctor));
            let table = self.vm_newest_table().unwrap_or(table);
            crate::nbvm::run_eval_code(self, &table, &proto, &caps, derived.is_some())
                .map_err(vm_to_exec)
        });
        self.eval_site_epoch = saved_epoch;
        result
    }

    /// CreateDynamicFunction's function, built on the VM from the parsed
    /// `(function anonymous(…) {…})` wrapper `program` in the global
    /// environment.
    ///
    /// # Errors
    /// As [`vm_eval_program`](Self::vm_eval_program).
    pub(crate) fn vm_dynamic_function(
        &mut self,
        program: &'static Program,
        strict: bool,
        realm: Option<usize>,
    ) -> Result<NanBox, ExecError> {
        // The function closes over its realm's global environment.
        let (g, this) = match realm.and_then(|i| self.created_realms.get(i)) {
            Some(r) => (r.global_scope.clone(), r.global_this),
            None => (self.global_scope.clone(), self.global_this),
        };
        // Built in its realm: the closure (and what it creates) belongs there,
        // and so does its code (installed there: its home realm).
        let guard = self.enter_realm(realm);
        let (table, proto) =
            match self.vm_eval_proto(program, strict, crate::nbvm::EVAL_DYN_FN, &[]) {
                Ok(tp) => tp,
                Err(e) => {
                    self.leave_realm(guard);
                    return Err(e);
                }
            };
        let env = self.env_value(g);
        let caps = [env, env, this];
        let r = crate::nbvm::run_eval_code(self, &table, &proto, &caps, false).map_err(vm_to_exec);
        self.leave_realm(guard);
        r
    }

    /// Eval code compiled for the VM (cached per program and flags), with the
    /// newest function table — extended when the code defines functions.
    fn vm_eval_proto(
        &mut self,
        program: &'static Program,
        strict: bool,
        flags: u8,
        privates: &[&str],
    ) -> Result<(crate::nbvm::FnTable, alloc::rc::Rc<crate::nbvm::FnProto>), ExecError> {
        // Before any VM run (a host calling `eval` on a fresh interpreter)
        // the table is empty.
        let table = self.vm_newest_table().unwrap_or_default();
        #[allow(unused_mut)]
        let mut key = (
            core::ptr::from_ref(program) as usize,
            u16::from(flags) | (u16::from(strict) << 8),
            privates.join("\n"),
        );
        // The functions it defines belong to the running realm (their
        // compiled code's memos and callees are that realm's): cached per
        // realm.
        if let Some(r) = self.cur_realm {
            key.2.push_str(&alloc::format!("\u{0}realm {r}"));
        }
        // Code compiled under an import referrer is stamped with it, so it is
        // cached per referrer.
        #[cfg(all(feature = "module", feature = "std"))]
        let referrer = self.dyn_import_referrer;
        #[cfg(all(feature = "module", feature = "std"))]
        if let Some(r) = referrer {
            key.2.push_str(&alloc::format!("\u{0}referrer {r}"));
        }
        // Eval code's stack frames name where it was compiled: it is cached
        // per call site (the innermost activation's function and site).
        let n = self.realm.vm_frames.len();
        if let Some((i, f)) = self
            .realm
            .vm_frames
            .iter()
            .enumerate()
            .rev()
            .find(|(_, f)| f.flags & crate::realm::FrameRec::NATIVE == 0)
        {
            let site = if i + 1 == n {
                self.realm.vm_site
            } else {
                f.site
            };
            key.2
                .push_str(&alloc::format!("\u{0}at {} {site} {}", f.func, f.flags));
        }
        let proto = match self.vm_eval_cache.get(&key) {
            Some(p) => alloc::rc::Rc::clone(p),
            None => {
                // The functions the code defines take the ids after the
                // table's; only they are compiled and stored (the table grows
                // in place, see `FnTable::extended`).
                let mut tail = crate::nbvm::ProtoVec::after(table.len());
                let proto = match crate::nbvm::compile_eval_code(
                    program, &mut tail, strict, flags, privates,
                ) {
                    Err(_e) => {
                        #[cfg(feature = "std")]
                        if std::env::var_os("KATAAN_DEBUG_EVAL").is_some() {
                            std::eprintln!("eval compile: {_e:?}: {}", program.source);
                        }
                        return Err(
                            self.compile_error(&_e, "the bytecode compiler refused this eval code")
                        );
                    }
                    Ok(p) => p,
                };
                #[allow(unused_mut)]
                let mut tail = tail.into_tail();
                #[allow(unused_mut)]
                let mut proto = proto;
                #[cfg(all(feature = "module", feature = "std"))]
                if let Some(r) = referrer {
                    for p in tail.iter_mut().chain(core::iter::once(&mut proto)) {
                        for op in &mut p.ops {
                            if let crate::nbvm::Op::DynImport { module, .. } = op
                                && *module == crate::nbvm::SCRIPT_REFERRER
                            {
                                *module = r;
                            }
                        }
                    }
                }
                // The stack-trace origin: a CommonJS module body (a
                // `Function` body compiled under its file as referrer, two
                // wrapper lines before its own first line), `Function` code
                // or eval code.
                #[allow(unused_mut)]
                let mut origin = crate::nbvm::srcpos::ScriptOrigin {
                    name: String::new(),
                    line_offset: 0,
                    kind: if flags & crate::nbvm::EVAL_DYN_FN != 0 {
                        crate::nbvm::srcpos::OriginKind::Function
                    } else {
                        crate::nbvm::srcpos::OriginKind::Eval
                    },
                    eval_origin: None,
                };
                #[cfg(all(feature = "module", feature = "std"))]
                if let Some(name) = referrer.and_then(|r| self.vm_referrer_key(r))
                    && flags & crate::nbvm::EVAL_DYN_FN != 0
                {
                    origin.name = String::from(name);
                    origin.line_offset = 2;
                    origin.kind = crate::nbvm::srcpos::OriginKind::CommonJs;
                }
                if matches!(
                    origin.kind,
                    crate::nbvm::srcpos::OriginKind::Eval
                        | crate::nbvm::srcpos::OriginKind::Function
                ) {
                    let global = self.global_this.as_handle().map(Handle::from_raw);
                    origin.eval_origin = Some(crate::nbvm::stack_trace::eval_origin(
                        &mut self.realm,
                        global,
                    ));
                }
                let origin = Some(alloc::rc::Rc::new(origin));
                for p in tail.iter_mut().chain(core::iter::once(&mut proto)) {
                    p.origin.clone_from(&origin);
                }
                if !tail.is_empty() {
                    // One growth chain with scripts and dynamic imports.
                    self.install_vm_table(table.extended(tail));
                }
                let rc = alloc::rc::Rc::new(proto);
                self.vm_eval_cache.insert(key, alloc::rc::Rc::clone(&rc));
                rc
            }
        };
        let table = self.vm_newest_table().unwrap_or(table);
        Ok((table, proto))
    }

    /// Binds eval code's (`eval_code`) or a Script's function declaration
    /// `name` = `value` in the variable environment `vs` (CreateGlobalFunctionBinding
    /// at the global one).
    fn bind_eval_function(&mut self, vs: &Scope, name: &str, value: NanBox, eval_code: bool) {
        let at_global = vs.ptr_eq(&self.global_scope);
        if eval_code && !at_global {
            vs.declare_deletable(name, value);
        } else {
            vs.declare(name, value);
        }
        if at_global && let Some(g) = self.global_this.as_handle().map(Handle::from_raw) {
            let deletable = eval_code || self.vm_running_contextified();
            let has_own = self.realm.has_own(g, name) || self.realm.accessor(g, name).is_some();
            let redefine_attrs = !has_own || !self.realm.property_is_non_configurable(g, name);
            if redefine_attrs {
                self.realm.clear_accessor(g, name);
            }
            self.realm.force_set_property(g, name, value);
            if redefine_attrs {
                self.realm.clear_readonly_property(g, name);
                self.realm.clear_hidden_property(g, name);
                if deletable {
                    self.realm.clear_non_configurable_property(g, name);
                } else {
                    self.realm.set_non_configurable_property(g, name);
                }
            }
            self.sync_global_binding_attrs(g, name);
        }
    }

    /// Enters the realm whose global environment roots `scope`, when realms
    /// were created and it is not the running one.
    fn enter_scope_realm(&mut self, scope: &Scope) -> Option<super::call::RealmGuard> {
        if self.created_realms.is_empty() {
            return None;
        }
        let realm = self.realm_of_scope(scope);
        (realm != self.cur_realm).then(|| self.enter_realm(realm))
    }

    /// Runs `f` with `scope` as the current lexical environment in strict or
    /// sloppy code.
    fn in_env<T>(
        &mut self,
        scope: Scope,
        strict: bool,
        f: impl FnOnce(&mut Self) -> Result<T, ExecError>,
    ) -> Result<T, ExecError> {
        // Module code's environments see its imports.
        #[cfg(all(feature = "module", feature = "std"))]
        let saved_imports = scope
            .module_imports()
            .map(|mi| core::mem::replace(&mut self.module_imports, mi));
        // An environment of a `$262.createRealm()` realm resolves against
        // that realm's global object.
        let guard = self.enter_scope_realm(&scope);
        let saved = core::mem::replace(&mut self.current, scope);
        let saved_strict = core::mem::replace(&mut self.strict, strict);
        let r = f(self);
        self.current = saved;
        self.strict = saved_strict;
        if let Some(g) = guard {
            self.leave_realm(g);
        }
        #[cfg(all(feature = "module", feature = "std"))]
        if let Some(mi) = saved_imports {
            self.module_imports = mi;
        }
        r
    }

    /// `GetValue` of a reference resolved by [`EnvReq::Ref`].
    fn ref_get(&mut self, reference: NanBox, name: &str) -> Result<NanBox, ExecError> {
        if let Some(h) = reference.as_handle().map(Handle::from_raw) {
            if let Some(fr) = self.realm.env_at(h) {
                return match fr.has_local(name).then(|| fr.get(name)).flatten() {
                    Some(v) if v.is_tdz() => Err(self.uninitialized(name)),
                    Some(v) => Ok(v),
                    None => self.read_ident_ref(name),
                };
            }
            // An object environment record's binding, re-checked by
            // GetBindingValue's `HasProperty`.
            if self.has_property_proxied(h, name)? {
                return self.read_member(h, name);
            }
            if self.strict {
                return Err(self.not_defined(name));
            }
            return Ok(NanBox::undefined());
        }
        self.read_ident_lexical(name)
    }

    /// `PutValue` of a reference resolved by [`EnvReq::Ref`].
    fn ref_put(&mut self, reference: NanBox, name: &str, value: NanBox) -> Result<(), ExecError> {
        #[cfg(all(feature = "module", feature = "std"))]
        if reference.as_handle().is_none() && self.visible_import(name).is_some() {
            return Err(self.const_assign());
        }
        if let Some(h) = reference.as_handle().map(Handle::from_raw) {
            if let Some(fr) = self.realm.env_at(h) {
                if !fr.has_local(name) {
                    return self.assign_to_name(name, value);
                }
                if fr.get(name).is_some_and(|v| v.is_tdz()) {
                    return Err(self.uninitialized(name));
                }
                if fr.is_const(name) {
                    return Err(self.const_assign());
                }
                if fr.is_soft_const(name) {
                    if self.strict {
                        return Err(self.const_assign());
                    }
                    return Ok(());
                }
                if fr.is_readonly_var(name) {
                    return self.readonly_var_write(name);
                }
                fr.declare(name, value);
                if fr.ptr_eq(&self.global_scope) {
                    self.sync_global_var(name, value);
                }
                return Ok(());
            }
            // SetMutableBinding of an object environment record re-checks
            // `HasProperty`: a strict write to a vanished binding throws.
            if !self.has_property_proxied(h, name)? && self.strict {
                return Err(self.not_defined(name));
            }
            let key = self.new_str(name);
            self.assign_member_value(h, key, value)?;
            return Ok(());
        }
        // Unresolvable when resolved (a binding the right-hand side created —
        // a direct eval's `var` — still takes the write).
        if self.current.set(name, value) {
            self.sync_global_var(name, value);
            return Ok(());
        }
        let was_own = reference.as_number().is_some_and(|n| n != 0.0);
        if let Some(g) = self.global_this.as_handle().map(Handle::from_raw)
            && was_own
            && (self.realm.has_own(g, name) || !self.strict)
        {
            if self.realm.property_is_readonly(g, name) {
                if self.strict {
                    let m = self.new_str(&alloc::format!(
                        "Cannot assign to read only property '{name}'"
                    ));
                    return Err(ExecError::Throw(self.make_error(N_TYPE_ERROR, Some(m))));
                }
                return Ok(());
            }
            let key = self.new_str(name);
            return self.assign_member_value(g, key, value);
        }
        if self.strict {
            return Err(self.not_defined(name));
        }
        self.declare_sloppy_global(name, value)
    }
}

// --- identifier references: `with` objects, assignment, Annex B ---
impl Interp {
    /// Assigns `value` to an existing target (an identifier or member).
    /// Finds the innermost active `with` object whose environment record provides
    /// `name` — i.e. it `HasProperty(name)` and `name` is not blocked by the
    /// object's `@@unscopables`. Returns the object handle, or `None` to fall back
    /// to the lexical scope chain.
    pub(crate) fn with_binding(&mut self, name: &str) -> Option<Handle> {
        // Error-swallowing wrapper (a throwing `has` trap / revoked proxy collapses
        // to "not a with binding") used by the assignment / `typeof` / `delete`
        // reference sites. The value-read path uses `with_binding_result` so the
        // trap's throw (a TypeError) propagates per HasBinding's `? HasProperty`.
        self.with_binding_result(name).unwrap_or(None)
    }

    /// `HasBinding`-aware resolution of a bare identifier against the enclosing
    /// `with` object frames, propagating any error thrown by an object environment
    /// record's `HasProperty` (a proxy `has` trap, a revoked proxy, or a throwing
    /// `@@unscopables` read).
    /// Whether execution is lexically inside at least one active `with (obj)`
    /// object environment. When it is, a bare-identifier reference's binding is
    /// resolved object-first (`with_binding_result`); the global-object
    /// write fallback (which assumes the reference resolved to the *global*
    /// environment record) must not short-circuit that — e.g. a `with`-provided
    /// binding deleted mid-assignment must still throw in strict mode rather than
    /// silently retargeting a like-named global property.
    pub(crate) fn in_with_scope(&self) -> bool {
        let mut frame = Some(self.current.clone());
        while let Some(s) = frame {
            if s.with_obj().is_some() {
                return true;
            }
            frame = s.parent();
        }
        false
    }

    pub(crate) fn with_binding_result(&mut self, name: &str) -> Result<Option<Handle>, ExecError> {
        // Walk the scope chain from innermost outward, interleaving lexical frames
        // with `with` object frames. A local binding shadows an enclosing `with`
        // object; a `with` object shadows a binding further out. The first frame
        // that either binds `name` locally or whose `with` object provides it wins.
        let mut frame = Some(self.current.clone());
        while let Some(s) = frame {
            if s.has_local(name) {
                // An inner lexical binding shadows any outer `with` object.
                return Ok(None);
            }
            if let Some(obj) = s.with_obj()
                && let Some(h) = obj.as_handle().map(Handle::from_raw)
                && let Some(found) = self.with_frame_provides(h, name)?
            {
                return Ok(Some(found));
            }
            frame = s.parent();
        }
        Ok(None)
    }

    /// Whether the `with` object `h` provides `name` as an environment binding:
    /// `HasProperty(name)` and not blocked by a truthy `@@unscopables[name]`.
    /// `Ok(Some(h))` if it provides it; `Ok(None)` to keep looking further out; an
    /// `Err` when `HasProperty` (a proxy `has` trap) or the `@@unscopables` read
    /// throws.
    fn with_frame_provides(&mut self, h: Handle, name: &str) -> Result<Option<Handle>, ExecError> {
        // HasBinding for an object environment record is `? HasProperty(bindings,
        // N)` — proxy-aware, so `with (new Proxy(o, {has(){…}}))` consults the
        // `has` trap to decide whether `N` is a binding (a trapless proxy forwards
        // to its target). A throwing / revoked / non-callable `has` trap propagates
        // as a TypeError rather than being swallowed.
        if !self.has_property_proxied(h, name)? {
            return Ok(None);
        }
        // `@@unscopables`: only an **Object** value blocks bindings (spec: `If
        // Type(unscopables) is Object`). A non-object (`''`, a number, `null`,
        // `undefined`) is ignored — note a heap string is a `Handle` too, so a bare
        // `as_handle()` check would wrongly treat `@@unscopables = ''` as an object.
        let unscopables_sym = self.well_known_symbol("unscopables");
        let unscopables_key = self.member_key(unscopables_sym);
        let unscopables_val = self.read_member(h, &unscopables_key)?;
        if self.is_object_value(unscopables_val)
            && let Some(u) = unscopables_val.as_handle().map(Handle::from_raw)
        {
            let blocked = self.read_member(u, name)?;
            if self.realm.truthy(blocked) {
                return Ok(None);
            }
        }
        Ok(Some(h))
    }

    /// Assigns `value` to the identifier reference `name`, applying `with`-object
    /// shadowing, the `const` reassignment check, and the strict/sloppy rules for
    /// an unresolvable reference. Shared by `assign_to` and `set_assign_ref`.
    pub(crate) fn assign_to_name(&mut self, name: &str, value: NanBox) -> Result<(), ExecError> {
        // An import binding is immutable.
        #[cfg(all(feature = "module", feature = "std"))]
        if self.visible_import(name).is_some() {
            return Err(self.const_assign());
        }
        // A bare identifier inside `with (obj)` assigns to the with-object's
        // property (via `[[Set]]`, so setters fire) when it provides the name.
        if let Some(h) = self.with_binding_result(name)? {
            // `SetMutableBinding(N, V, S)` for an object environment record re-checks
            // `? HasProperty(bindingObject, N)` (a second `has` trap) after the
            // `HasBinding` resolution: if the binding no longer exists and the
            // reference is strict, throw a ReferenceError; otherwise still `[[Set]]`.
            if !self.has_property_proxied(h, name)? && self.strict {
                let m = self.new_str(&alloc::format!("{name} is not defined"));
                return Err(ExecError::Throw(
                    self.make_error(N_REFERENCE_ERROR, Some(m)),
                ));
            }
            let key = self.new_str(name);
            self.assign_member_value(h, key, value)?;
            return Ok(());
        }
        // Assigning to a lexical binding still in its temporal dead zone (a
        // destructuring-assignment target `({ x } = …)` / `[x] = …` naming a
        // `let`/`const` before its declaration executes) is a ReferenceError.
        if self.current.get(name).is_some_and(|v| v.is_tdz()) {
            let msg = self.new_str(&alloc::format!(
                "Cannot access '{name}' before initialization"
            ));
            return Err(ExecError::Throw(
                self.make_error(N_REFERENCE_ERROR, Some(msg)),
            ));
        }
        // Reassigning a `const` binding is a TypeError.
        if self.current.is_const(name) {
            let m = self.new_str("Assignment to constant variable.");
            return Err(ExecError::Throw(self.make_error(N_TYPE_ERROR, Some(m))));
        }
        // A named-function-expression name is a soft immutable binding: strict
        // reassignment throws, sloppy silently drops the write (`function fn() {
        // fn &&= 1; }` leaves `fn` bound to the function).
        if self.current.is_soft_const(name) {
            if self.strict {
                let m = self.new_str("Assignment to constant variable.");
                return Err(ExecError::Throw(self.make_error(N_TYPE_ERROR, Some(m))));
            }
            return Ok(());
        }
        // A global `var` whose global-object property is non-writable: the
        // write is that property's failed `[[Set]]`.
        if self.current.is_readonly_var(name) {
            return self.readonly_var_write(name);
        }
        if self.current.set(name, value) {
            // A global `var` is mirrored as a property of the global object; keep
            // the two in step so `this.x` sees the assignment.
            self.sync_global_var(name, value);
            return Ok(());
        }
        {
            // A property on the global object (created via `this.x = …` /
            // `globalThis.x = …`, or a global `var`) is a *resolvable* reference:
            // assignment updates that property — in strict mode too. Only a truly
            // *unresolvable* reference (no binding and no global-object property)
            // is a strict-mode ReferenceError. Mirrors the read path's
            // global-object own-property fallback (`read_ident_ref`). Skipped
            // inside a `with` scope, where the reference is resolved object-first
            // and a deleted binding must still reach the strict-mode throw below.
            if !self.in_with_scope()
                && let Some(g) = self.global_this.as_handle().map(Handle::from_raw)
                && self.realm.has_own(g, name)
            {
                // An own *accessor* (`Object.defineProperty(globalThis, n, {set})`)
                // is written through `[[Set]]`: its setter runs (strict mode with
                // no setter throws) rather than the write being dropped.
                if self.realm.accessor(g, name).is_some() {
                    let key = self.new_str(name);
                    self.assign_member_value(g, key, value)?;
                    return Ok(());
                }
                // …but a *non-writable* one (`NaN`, `Infinity`, `undefined`)
                // rejects the write. `PutValue` on a strict reference whose
                // `[[Set]]` returns false is a TypeError; sloppy code silently
                // ignores it.
                if self.realm.property_is_readonly(g, name) {
                    if self.strict {
                        let m = self.new_str(&alloc::format!(
                            "Cannot assign to read only property '{name}'"
                        ));
                        return Err(ExecError::Throw(self.make_error(N_TYPE_ERROR, Some(m))));
                    }
                    return Ok(());
                }
                self.realm.set_property(g, name, value);
                return Ok(());
            }
            // Strict mode forbids creating an implicit global.
            if self.strict {
                let m = self.new_str(&alloc::format!("{name} is not defined"));
                return Err(ExecError::Throw(
                    self.make_error(N_REFERENCE_ERROR, Some(m)),
                ));
            }
            // Sloppy mode: assigning to an unresolvable reference creates a property
            // on the *global* object (not a binding in the current scope), so it is
            // visible after a block/loop scope is popped.
            self.declare_sloppy_global(name, value)?;
        }
        Ok(())
    }

    /// A write to a global `var` binding whose global-object property is
    /// non-writable (`Scope::is_readonly_var`): `PutValue`'s `[[Set]]` fails —
    /// a TypeError in strict code, silently dropped in sloppy code.
    pub(crate) fn readonly_var_write(&mut self, name: &str) -> Result<(), ExecError> {
        if self.strict {
            let m = self.new_str(&alloc::format!(
                "Cannot assign to read only property '{name}' of object"
            ));
            return Err(ExecError::Throw(self.make_error(N_TYPE_ERROR, Some(m))));
        }
        Ok(())
    }

    /// Writes a block-level function value to its `var`-hoisted binding in the
    /// current variable environment (Annex B.3.3 / B.3.4 runtime update). When the
    /// variable environment is the global scope, see
    /// [`annexb_set_global`](Self::annexb_set_global).
    pub(crate) fn annexb_update_var(&mut self, name: &str, value: NanBox) -> Result<(), ExecError> {
        let scope = self.var_scope.clone();
        self.annexb_set_var(&scope, name, value)
    }

    /// The Annex B copy of a block function's value into the `var` binding of
    /// `scope`, a variable environment: its `SetMutableBinding(F, fobj, false)`.
    pub(crate) fn annexb_set_var(
        &mut self,
        scope: &Scope,
        name: &str,
        value: NanBox,
    ) -> Result<(), ExecError> {
        if scope.ptr_eq(&self.global_scope)
            && let Some(g) = self.global_this.as_handle().map(Handle::from_raw)
        {
            return self.annexb_set_global(g, name, value);
        }
        scope.declare(name, value);
        Ok(())
    }

    /// The global Environment Record's `SetMutableBinding(F, fobj, false)` for an
    /// Annex B block function (B.3.2.2 / B.3.2.3), where global `var`/function
    /// bindings live on the global object: a sloppy `[[Set]]`. An existing
    /// accessor runs its setter (and leaves the binding as the getter reports it);
    /// an existing non-writable property silently keeps its value.
    fn annexb_set_global(&mut self, g: Handle, name: &str, value: NanBox) -> Result<(), ExecError> {
        if self.realm.accessor(g, name).is_some() {
            let strict = core::mem::replace(&mut self.strict, false);
            let key = self.new_str(name);
            let r = self.assign_member_value(g, key, value);
            self.strict = strict;
            return r.map(|_| ());
        }
        if self.realm.has_own(g, name) && self.realm.property_is_readonly(g, name) {
            return Ok(());
        }
        self.global_scope.declare(name, value);
        self.realm.set_property(g, name, value);
        Ok(())
    }
}
