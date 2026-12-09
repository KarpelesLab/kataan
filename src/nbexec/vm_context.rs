//! The engine side of the host's `node:vm` (`src/host/vm.rs`): contexts and
//! Scripts.
//!
//! A **context** is a realm made by [`Interp::create_realm_env`] (its own
//! intrinsics, so `vm.runInNewContext("Array") !== Array`) whose global
//! object is then *replaced* by the object being contextified — the
//! sandbox. The realm keeps its built-ins as global-scope bindings only,
//! so they resolve as bare names without becoming properties of the
//! sandbox, while everything else lives on the sandbox itself:
//!
//! - a name the global scope does not bind resolves through the global
//!   object fallback, which is now the sandbox — live, so a property the
//!   embedder adds later is seen by code that runs later (or by a closure
//!   the context left behind);
//! - a global `var`/function declaration, an implicit global and a
//!   `this.x = …` / `globalThis.x = …` write become properties of the
//!   sandbox (configurable, as Node makes them);
//! - a write to the sandbox from outside reaches the realm's mirror
//!   binding (the global-object write sync matches a created realm by its
//!   global object), and a sandbox property named like a built-in shadows
//!   it from the start.
//!
//! The context's global `this` value (a script's top-level `this`, a sloppy
//! function's `this`) and its `globalThis` are a proxy the host puts in
//! front of the sandbox ([`Interp::vm_set_global_proxy`]), which also
//! exposes the built-ins as properties (`globalThis.Array`), as Node's
//! global proxy does.
//!
//! Collection goes on while contexts exist, and a context's realm is freed
//! once nothing reaches it: not its sandbox, nor its global proxy, nor any
//! function or environment of it (see "Realms" in `gc`).

use super::*;

/// The hidden property of a contextified object naming its realm.
#[cfg(feature = "host")]
const VM_CONTEXT_REALM: &str = "\u{0}vm_context";

/// The engine's globals that are the host's in Node (V8 contexts have none
/// of them).
#[cfg(feature = "host")]
const VM_HOST_GLOBALS: [&str; 8] = [
    "atob",
    "btoa",
    "clearInterval",
    "clearTimeout",
    "queueMicrotask",
    "setInterval",
    "setTimeout",
    "structuredClone",
];

/// What a [`Interp::vm_parse_script`] failure reports: the V8-worded
/// message and where it is.
#[cfg(feature = "host")]
pub(crate) struct VmSyntaxError {
    /// The message, worded as V8's (`Unexpected token 'export'`).
    pub message: String,
    /// The source context Node heads the error's stack with
    /// (`file:line`, the line, a caret, a blank line).
    pub head: String,
}

#[cfg(feature = "host")]
impl Interp {
    /// A new realm for a context, without the globals a V8 context lacks
    /// (the timers and the other web-platform functions the engine
    /// provides: Node's contexts get none of them).
    fn vm_context_realm_new(&mut self) -> usize {
        let idx = self.create_realm_env();
        let scope = self.created_realms[idx].global_scope.clone();
        let g = self.created_realms[idx]
            .global_this
            .as_handle()
            .map(Handle::from_raw);
        for name in VM_HOST_GLOBALS {
            scope.delete_local(name);
            if let Some(g) = g {
                self.realm.delete_property(g, name);
            }
        }
        idx
    }

    /// Sets the hidden (internal) property `key` of `obj`, even when `obj`
    /// is frozen.
    fn vm_set_internal(&mut self, obj: Handle, key: &str, value: NanBox) {
        self.realm.force_set_property(obj, key, value);
        self.realm.mark_hidden(obj, key);
    }

    /// A new context that keeps its realm's own ordinary global object, and
    /// that object (`vm.constants.DONT_CONTEXTIFY`). `strings` and
    /// `own_jobs` as for [`vm_contextify`](Self::vm_contextify).
    pub(crate) fn vm_new_context(&mut self, strings: bool, own_jobs: bool) -> Handle {
        let idx = self.vm_context_realm_new();
        let r = &mut self.created_realms[idx];
        r.strings_allowed = strings;
        r.own_jobs = own_jobs;
        let g = r.global_this.as_handle().map(Handle::from_raw);
        let g = g.unwrap_or_else(|| self.realm.new_object());
        self.vm_set_internal(g, VM_CONTEXT_REALM, NanBox::number(idx as f64));
        g
    }

    /// Contextifies `sandbox`: builds a new realm whose global object is
    /// `sandbox` (see the module docs) and returns the global object the
    /// realm was built with, which holds its built-ins as properties.
    /// `strings`: whether its code may generate code from strings (`eval`,
    /// `Function(…)`); `own_jobs`: whether the promise jobs a script run in
    /// it queues run right after it (`microtaskMode: 'afterEvaluate'`).
    pub(crate) fn vm_contextify(
        &mut self,
        sandbox: Handle,
        strings: bool,
        own_jobs: bool,
    ) -> NanBox {
        let idx = self.vm_context_realm_new();
        let fresh = self.created_realms[idx].global_this;
        let scope = self.created_realms[idx].global_scope.clone();
        let sb = NanBox::handle(sandbox.to_raw());
        // The global object's writes must reach the global bindings: never
        // inlined (as for every global object, see `install_globals`).
        self.realm.add_jit_flags(
            sandbox,
            crate::object::JIT_FLAG_NO_INLINE_SET | crate::object::JIT_FLAG_GLOBAL,
        );
        // The realm's captured intrinsics (`intrinsic_global`) move to the
        // new global object, so that a sandbox property named like a
        // built-in never stands in for the engine's own.
        if let Some(g) = fresh.as_handle().map(Handle::from_raw) {
            for key in self.realm.object_all_keys(g) {
                if key.starts_with(INTRINSIC_GLOBAL_PREFIX)
                    && let Some(v) = self.realm.get_property(g, &key)
                {
                    self.vm_set_internal(sandbox, &key, v);
                }
            }
        }
        scope.set(INTRINSIC_GLOBAL_OWNER, sb);
        scope.set("globalThis", sb);
        // A sandbox property shadows the like-named built-in binding: the
        // binding mirrors it (an accessor is reached through the object).
        for key in self.realm.object_all_keys(sandbox) {
            if crate::realm::is_internal_key(&key)
                || !scope.has_local(&key)
                || scope.has_lexical(&key)
            {
                continue;
            }
            if self.realm.accessor(sandbox, &key).is_some() {
                scope.delete_local(&key);
            } else if let Some(v) = self.realm.get_property(sandbox, &key) {
                scope.set(&key, v);
            }
        }
        let r = &mut self.created_realms[idx];
        r.global_this = sb;
        r.contextified = true;
        r.strings_allowed = strings;
        r.own_jobs = own_jobs;
        self.vm_set_internal(sandbox, VM_CONTEXT_REALM, NanBox::number(idx as f64));
        crate::env::bump_global_binding_epoch();
        fresh
    }

    /// Makes `proxy` the global `this` value and `globalThis` of the context
    /// whose global object is `sandbox`: the proxy in front of it that also
    /// exposes the built-ins as properties, as Node's global proxy does.
    pub(crate) fn vm_set_global_proxy(&mut self, sandbox: Handle, proxy: NanBox) {
        if let Some(idx) = self.vm_context_realm(sandbox) {
            let r = &mut self.created_realms[idx];
            r.this_value = Some(proxy);
            r.global_scope.set("globalThis", proxy);
        }
    }

    /// Whether context `idx` runs a script's promise jobs right after it
    /// (`microtaskMode: 'afterEvaluate'`).
    pub(crate) fn vm_context_own_jobs(&self, idx: usize) -> bool {
        self.created_realms.get(idx).is_some_and(|r| r.own_jobs)
    }

    /// The realm of the contextified object `obj`, if it is one.
    pub(crate) fn vm_context_realm(&self, obj: Handle) -> Option<usize> {
        let n = self
            .realm
            .get_property(obj, VM_CONTEXT_REALM)?
            .as_number()?;
        let idx = n as usize;
        self.created_realms
            .get(idx)
            .filter(|r| r.global_this.as_handle() == Some(obj.to_raw()))
            .map(|_| idx)
    }
}

impl Interp {
    /// The running realm's global `this` value: its global object, or a
    /// `node:vm` context's proxy in front of it.
    pub(crate) fn global_this_value(&self) -> NanBox {
        self.cur_realm
            .and_then(|i| self.created_realms.get(i))
            .and_then(|r| r.this_value)
            .unwrap_or(self.global_this)
    }

    /// Whether the running realm's global object is a contextified one.
    pub(crate) fn vm_running_contextified(&self) -> bool {
        self.cur_realm
            .and_then(|i| self.created_realms.get(i))
            .is_some_and(|r| r.contextified)
    }

    /// `HostEnsureCanCompileStrings` for the running realm: an `EvalError`
    /// when it is a context made with `codeGeneration: { strings: false }`.
    pub(crate) fn ensure_can_compile_strings(&mut self) -> Result<(), ExecError> {
        let refused = self
            .cur_realm
            .and_then(|i| self.created_realms.get(i))
            .is_some_and(|r| !r.strings_allowed);
        if refused {
            let m = self.new_str("Code generation from strings disallowed for this context");
            return Err(ExecError::Throw(self.make_error(N_EVAL_ERROR, Some(m))));
        }
        Ok(())
    }
}

#[cfg(feature = "host")]
impl Interp {
    /// Parses `text` with the Script goal symbol, as `vm.Script` compiles:
    /// a top-level `import`/`export` is a SyntaxError (where the unit
    /// grammar of [`crate::parser::Parser::parse_program`] would infer a
    /// module). `file` names the source in the error's context head, which
    /// leaves out the first `head` and the last `tail` bytes (a wrapper's:
    /// a failure there is the code's end of input).
    pub(crate) fn vm_parse_script(
        text: &str,
        file: &str,
        head: usize,
        tail: usize,
    ) -> Result<crate::ast::Program, VmSyntaxError> {
        let bytes = text.as_bytes();
        let code_end = bytes.len().saturating_sub(tail).max(head);
        let shown = bytes.get(head..code_end).unwrap_or(bytes);
        // (The Script goal: `import`/`export` are not module items.)
        let e = match crate::parser::Parser::parse_eval_program(
            bytes,
            false,
            false,
            false,
            false,
            &[],
            false,
        ) {
            Ok(program) => return Ok(program),
            Err(e) => e,
        };
        let span = e.span().map(|s| (s.start as usize, s.end as usize));
        let module_item = span
            .filter(|_| alloc::format!("{e}").contains("`import`/`export` may only appear"))
            .and_then(|(at, _)| bytes.get(at..).map(|rest| (at, rest)));
        if let Some((at, rest)) = module_item {
            let message = if rest.starts_with(b"import") {
                "Cannot use import statement outside a module"
            } else {
                "Unexpected token 'export'"
            };
            let at = at.saturating_sub(head);
            return Err(VmSyntaxError {
                message: String::from(message),
                head: crate::error::syntax_context(file, shown, at, at + 6),
            });
        }
        let message = e.js_message(bytes);
        // The end of the input (or a failure in a wrapper's tail, which is
        // the code's end): Node draws no caret, only the line up to its end.
        let at_end = span.is_some_and(|(at, _)| at >= code_end);
        if at_end || message == "Unexpected end of input" {
            return Err(VmSyntaxError {
                message: String::from("Unexpected end of input"),
                head: end_context(file, shown),
            });
        }
        Err(VmSyntaxError {
            message,
            head: e.source_context(file, shown, head),
        })
    }

    /// Runs `program` as a Script in the global environment of `context`
    /// (a [`vm_contextify`](Self::vm_contextify) realm) or, for `None`, of
    /// the main realm, its stack frames naming `name` (`line_offset` lines
    /// subtracted from the lines recorded), and returns its completion
    /// value. Top-level `let`/`const`/`class` persist in that environment
    /// across runs, as a Script's do.
    ///
    /// # Errors
    /// What the script throws, a global declaration conflict, or a host
    /// interrupt.
    pub(crate) fn vm_run_script(
        &mut self,
        program: &'static crate::ast::Program,
        name: &str,
        line_offset: u32,
        context: Option<usize>,
    ) -> Result<NanBox, ExecError> {
        let realm = context.filter(|i| *i < self.created_realms.len());
        let guard = self.enter_realm(realm);
        let saved_current = core::mem::replace(&mut self.current, self.global_scope.clone());
        let saved_var_scope = core::mem::replace(&mut self.var_scope, self.global_scope.clone());
        // (The script's own `this` is its global object's, not the caller's.)
        let saved_this = core::mem::replace(&mut self.this_val, NanBox::undefined());
        let saved_new_target = core::mem::replace(&mut self.new_target, NanBox::undefined());
        let saved_strict = core::mem::replace(&mut self.strict, false);
        let pending = self.script_origin.take();
        self.script_origin = Some(alloc::rc::Rc::new(crate::nbvm::srcpos::ScriptOrigin {
            name: String::from(name),
            line_offset,
            kind: crate::nbvm::srcpos::OriginKind::Script,
            eval_origin: None,
        }));
        // (The run may collect: what this frame restores afterwards is held.
        // The caller's realm and globals are `enter_realm`'s, held by it.)
        let held = self.hold_env(super::gc::HeldEnv {
            realm: self.cur_realm,
            scopes: alloc::vec![saved_current.clone(), saved_var_scope.clone()],
            vals: alloc::vec![saved_this, saved_new_target],
            handles: Vec::new(),
        });
        let r = self.with_rooted_run(&[], |i, collect| i.run_script(program, collect));
        self.release_env(held);
        self.script_origin = pending;
        self.current = saved_current;
        self.var_scope = saved_var_scope;
        self.this_val = saved_this;
        self.new_target = saved_new_target;
        self.strict = saved_strict;
        self.leave_realm(guard);
        r
    }

    /// [`vm_run_script`](Self::vm_run_script) with the promise jobs the
    /// script queues run right after it, ahead of those queued before it
    /// (which keep their place): a context's `microtaskMode:
    /// 'afterEvaluate'`, as if the context had its own job queue.
    ///
    /// # Errors
    /// As [`vm_run_script`](Self::vm_run_script), or what a job throws.
    pub(crate) fn vm_run_script_own_jobs(
        &mut self,
        program: &'static crate::ast::Program,
        name: &str,
        line_offset: u32,
        context: Option<usize>,
    ) -> Result<NanBox, ExecError> {
        let before = core::mem::take(&mut self.microtasks);
        // (Set aside, the jobs queued before are held: the run and its jobs
        // may collect.)
        let mut handles = Vec::new();
        for j in &before {
            super::gc::gc_root_job(j, &mut handles);
        }
        let held = self.hold_env(super::gc::HeldEnv {
            realm: self.cur_realm,
            handles,
            ..Default::default()
        });
        let mut r = self.vm_run_script(program, name, line_offset, context);
        if r.is_ok() {
            r = self.drain_microtasks().and(r);
        }
        self.release_env(held);
        let left = core::mem::replace(&mut self.microtasks, before);
        self.microtasks.extend(left);
        r
    }
}

/// The context head of a syntax error at the end of `source`: its last
/// line, under it as many spaces as it has columns (and no caret).
#[cfg(feature = "host")]
fn end_context(file: &str, source: &[u8]) -> String {
    let start = source
        .iter()
        .rposition(|&b| b == b'\n')
        .map_or(0, |i| i + 1);
    let line_no = source.iter().filter(|&&b| b == b'\n').count() + 1;
    let text = String::from_utf8_lossy(&source[start..]);
    let text = text.strip_suffix('\r').unwrap_or(&text);
    let pad: String = text
        .encode_utf16()
        .map(|u| if u == u16::from(b'\t') { '\t' } else { ' ' })
        .collect();
    alloc::format!("{file}:{line_no}\n{text}\n{pad}\n\n")
}
