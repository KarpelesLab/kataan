//! The host half of decorators (the TC39 decorators proposal, with decorator
//! metadata): what an [`Op::Decorator`](crate::nbvm::Op::Decorator) step asks
//! of the interpreter, and the built-in functions a decorator's context object
//! carries (`addInitializer`, `access.get` / `set` / `has`).
//!
//! The compiler (`crate::nbvm`'s class lowering) decides *when* each step
//! runs — the evaluation and application order of ClassDefinitionEvaluation —
//! and keeps the lists the steps fill (initializers, extra initializers) in
//! hidden cells of the class scope. A step here only applies one element's
//! decorators, runs one list, or makes / installs the metadata object.
//!
//! Values held across the user code a step calls (a decorator, an
//! initializer) are safe without rooting: the step is a plain VM-to-host
//! crossing, and a VM run nested under it never collects (see
//! `crate::realm::host_roots`).

use super::*;
use crate::nbvm::{
    DEC_APPLY, DEC_META_NEW, DEC_META_SET, DEC_RUN_CHAIN, DEC_RUN_EXTRA, DF_PRIVATE, DF_STATIC,
    DK_ACCESSOR, DK_CLASS, DK_FIELD, DK_GETTER, DK_METHOD, DK_SETTER,
};

/// Hidden slot of an `addInitializer` state object: the list it appends to.
const ST_LIST: &str = "\0decList";
/// Hidden slot of an `addInitializer` state object: decoration finished.
const ST_DONE: &str = "\0decDone";
/// Hidden slot of an access-object state: the element's key (a property key,
/// or a private name's key string).
const ST_KEY: &str = "\0decKey";
/// Hidden slot of an access-object state: whether the key is a private name.
const ST_PRIVATE: &str = "\0decPriv";

/// A host error back as an interpreter completion.
fn host_to_exec(e: crate::nbvm::HostError) -> ExecError {
    match e {
        crate::nbvm::HostError::Thrown(v) => ExecError::Throw(v),
        crate::nbvm::HostError::Fault => ExecError::Unsupported("decorator step"),
    }
}

impl Interp {
    /// [`crate::nbvm::VmHost::decorator_op`]'s body.
    pub(super) fn decorator_step(
        &mut self,
        mode: u8,
        flags: u8,
        args: &[NanBox],
    ) -> Result<NanBox, ExecError> {
        let arg = |i: usize| args.get(i).copied().unwrap_or_else(NanBox::undefined);
        match mode {
            DEC_APPLY => self.dec_apply(flags, arg(0), arg(1), arg(2), arg(3), arg(4)),
            DEC_RUN_CHAIN => {
                let mut v = arg(2);
                for f in self.dec_list(arg(0)) {
                    v = self.call_with_this(f, arg(1), &[v])?;
                }
                Ok(v)
            }
            DEC_RUN_EXTRA => {
                for f in self.dec_list(arg(0)) {
                    self.call_with_this(f, arg(1), &[])?;
                }
                Ok(NanBox::undefined())
            }
            DEC_META_NEW => {
                // OrdinaryObjectCreate(? Get(superclass, @@metadata)), a
                // non-object parent (no heritage, `extends null`, a class
                // without metadata) being `null`.
                let mut parent = None;
                if let Some(sup) = args.first().copied().filter(|v| self.is_object_value(*v)) {
                    let sym = self.well_known_symbol("metadata");
                    let p =
                        crate::nbvm::VmHost::get_member(self, sup, sym).map_err(host_to_exec)?;
                    if self.is_object_value(p) {
                        parent = p.as_handle().map(Handle::from_raw);
                    }
                }
                Ok(NanBox::handle(
                    self.realm.new_object_with_proto(parent).to_raw(),
                ))
            }
            DEC_META_SET => {
                // DefinePropertyOrThrow(C, @@metadata, { [[Value]]: metadata,
                // [[Writable]]: true, [[Enumerable]]: false,
                // [[Configurable]]: true }).
                let sym = self.well_known_symbol("metadata");
                crate::nbvm::VmHost::define_data(self, arg(0), sym, arg(1), 1 | 4)
                    .map_err(host_to_exec)?;
                Ok(NanBox::undefined())
            }
            _ => Err(ExecError::Unsupported("decorator step")),
        }
    }

    /// The elements of a compiler-made list (an internal array).
    fn dec_list(&self, list: NanBox) -> Vec<NanBox> {
        list.as_handle()
            .map(Handle::from_raw)
            .and_then(|h| self.realm.array_elements(h))
            .map(<[NanBox]>::to_vec)
            .unwrap_or_default()
    }

    /// ApplyDecoratorsToElementDefinition / ApplyDecoratorsToClassDefinition
    /// for one element (or the class): `decs` is the internal array
    /// `[decorator, receiver, …]` in application order (the last-written
    /// decorator first), `extras` the list `addInitializer` appends to.
    ///
    /// Returns the decorated value: the new method / getter / setter / class;
    /// for a field, the list of initializers its decorators returned (to run
    /// after the field's own initializer, first-written decorator first); for
    /// an auto-accessor (`value` is the internal array `[get, set]`), the
    /// array `[get, set, initializers]`.
    fn dec_apply(
        &mut self,
        flags: u8,
        value: NanBox,
        key: NanBox,
        decs: NanBox,
        metadata: NanBox,
        extras: NanBox,
    ) -> Result<NanBox, ExecError> {
        let kind = flags & 7;
        let is_static = flags & DF_STATIC != 0;
        let private = flags & DF_PRIVATE != 0;
        let decs = self.dec_list(decs);
        let (mut value, mut getter, mut setter) = (value, NanBox::undefined(), NanBox::undefined());
        if kind == DK_ACCESSOR {
            let gs = self.dec_list(value);
            getter = gs.first().copied().unwrap_or_else(NanBox::undefined);
            setter = gs.get(1).copied().unwrap_or_else(NanBox::undefined);
            value = NanBox::undefined();
        }
        // Initializers returned by field / accessor decorators, each prepended
        // (so the outermost decorator's runs first).
        let mut inits: Vec<NanBox> = Vec::new();
        for pair in decs.chunks(2) {
            let (dec, recv) = (
                pair[0],
                pair.get(1).copied().unwrap_or_else(NanBox::undefined),
            );
            let state = self.realm.new_object();
            self.realm.set_hidden_property(state, ST_LIST, extras);
            self.realm
                .set_hidden_property(state, ST_DONE, NanBox::boolean(false));
            let context = self.dec_context(kind, key, is_static, private, state, metadata);
            let input = match kind {
                DK_FIELD => NanBox::undefined(),
                DK_ACCESSOR => {
                    let o = self.realm.new_object();
                    self.realm.set_property(o, "get", getter);
                    self.realm.set_property(o, "set", setter);
                    NanBox::handle(o.to_raw())
                }
                _ => value,
            };
            if !self.is_callable_value(dec) {
                return Err(self.type_error("a decorator must be a function"));
            }
            let r = self.call_with_this(dec, recv, &[input, context]);
            self.realm
                .set_hidden_property(state, ST_DONE, NanBox::boolean(true));
            let r = r?;
            let undef = matches!(r.unpack(), Unpacked::Undefined);
            match kind {
                DK_FIELD => {
                    if self.is_callable_value(r) {
                        inits.insert(0, r);
                    } else if !undef {
                        return Err(self
                            .type_error("a field decorator must return a function or undefined"));
                    }
                }
                DK_ACCESSOR => {
                    if self.is_object_value(r) {
                        for (name, slot) in [("get", 0u8), ("set", 1), ("init", 2)] {
                            let k = self.new_str(name);
                            let v = crate::nbvm::VmHost::get_member(self, r, k)
                                .map_err(host_to_exec)?;
                            if self.is_callable_value(v) {
                                match slot {
                                    0 => getter = v,
                                    1 => setter = v,
                                    _ => inits.insert(0, v),
                                }
                            } else if !matches!(v.unpack(), Unpacked::Undefined) {
                                return Err(self.type_error(&alloc::format!(
                                    "an accessor decorator's `{name}` must be a function or undefined"
                                )));
                            }
                        }
                    } else if !undef {
                        return Err(self.type_error(
                            "an accessor decorator must return an object or undefined",
                        ));
                    }
                }
                _ => {
                    if self.is_callable_value(r) {
                        value = r;
                    } else if !undef {
                        return Err(
                            self.type_error("a decorator must return a function or undefined")
                        );
                    }
                }
            }
        }
        Ok(match kind {
            DK_FIELD => NanBox::handle(self.realm.new_array(inits).to_raw()),
            DK_ACCESSOR => {
                let inits = NanBox::handle(self.realm.new_array(inits).to_raw());
                NanBox::handle(
                    self.realm
                        .new_array(alloc::vec![getter, setter, inits])
                        .to_raw(),
                )
            }
            _ => value,
        })
    }

    /// CreateDecoratorContextObject (with the metadata proposal's `metadata`).
    fn dec_context(
        &mut self,
        kind: u8,
        key: NanBox,
        is_static: bool,
        private: bool,
        state: Handle,
        metadata: NanBox,
    ) -> NanBox {
        let ctx = self.realm.new_object();
        let kind_str = match kind {
            DK_METHOD => "method",
            DK_GETTER => "getter",
            DK_SETTER => "setter",
            DK_ACCESSOR => "accessor",
            DK_FIELD => "field",
            _ => "class",
        };
        let kv = self.new_str(kind_str);
        self.realm.set_property(ctx, "kind", kv);
        if kind == DK_CLASS {
            self.realm.set_property(ctx, "name", key);
        } else {
            let access = self.dec_access_object(kind, key, private);
            self.realm.set_property(ctx, "access", access);
            self.realm
                .set_property(ctx, "static", NanBox::boolean(is_static));
            self.realm
                .set_property(ctx, "private", NanBox::boolean(private));
            let name = if private {
                // A private name's key string is `\0#desc@v<id><kind>`: its
                // description is `#desc`.
                let text = key
                    .as_handle()
                    .and_then(|h| self.realm.string_value(Handle::from_raw(h)))
                    .unwrap_or_default();
                let desc = text
                    .trim_start_matches('\0')
                    .rsplit_once('@')
                    .map_or(text.as_str(), |(d, _)| d)
                    .trim_start_matches('\0');
                let desc = String::from(desc);
                self.new_str(&desc)
            } else {
                key
            };
            self.realm.set_property(ctx, "name", name);
        }
        let add = self.realm.new_bound_native(N_DEC_ADD_INIT, state);
        self.install_fn_name_length(add, "addInitializer", 1);
        self.realm
            .set_property(ctx, "addInitializer", NanBox::handle(add.to_raw()));
        self.realm.set_property(ctx, "metadata", metadata);
        NanBox::handle(ctx.to_raw())
    }

    /// CreateDecoratorAccessObject.
    fn dec_access_object(&mut self, kind: u8, key: NanBox, private: bool) -> NanBox {
        let access = self.realm.new_object();
        let state = self.realm.new_object();
        self.realm.set_hidden_property(state, ST_KEY, key);
        self.realm
            .set_hidden_property(state, ST_PRIVATE, NanBox::boolean(private));
        if matches!(kind, DK_FIELD | DK_METHOD | DK_ACCESSOR | DK_GETTER) {
            let g = self.realm.new_bound_native(N_DEC_ACCESS_GET, state);
            self.install_fn_name_length(g, "", 1);
            self.realm
                .set_property(access, "get", NanBox::handle(g.to_raw()));
        }
        if matches!(kind, DK_FIELD | DK_ACCESSOR | DK_SETTER) {
            let s = self.realm.new_bound_native(N_DEC_ACCESS_SET, state);
            self.install_fn_name_length(s, "", 2);
            self.realm
                .set_property(access, "set", NanBox::handle(s.to_raw()));
        }
        let h = self.realm.new_bound_native(N_DEC_ACCESS_HAS, state);
        self.install_fn_name_length(h, "has", 1);
        self.realm
            .set_property(access, "has", NanBox::handle(h.to_raw()));
        NanBox::handle(access.to_raw())
    }

    /// A call of one of the context object's built-ins (`id` one of the
    /// `N_DEC_*` bound natives, `target` its state object).
    pub(super) fn decorator_native(
        &mut self,
        id: u16,
        target: Handle,
        args: &[NanBox],
    ) -> Result<NanBox, ExecError> {
        let arg = |i: usize| args.get(i).copied().unwrap_or_else(NanBox::undefined);
        if id == N_DEC_ADD_INIT {
            let done = self
                .realm
                .get_property(target, ST_DONE)
                .is_some_and(|v| self.realm.truthy(v));
            if done {
                return Err(self
                    .type_error("addInitializer may not be called after decoration has finished"));
            }
            let init = arg(0);
            if !self.is_callable_value(init) {
                return Err(self.type_error("an initializer must be a function"));
            }
            if let Some(list) = self
                .realm
                .get_property(target, ST_LIST)
                .and_then(|v| v.as_handle())
                .map(Handle::from_raw)
            {
                self.realm.array_push(list, init);
            }
            return Ok(NanBox::undefined());
        }
        let key = self
            .realm
            .get_property(target, ST_KEY)
            .unwrap_or_else(NanBox::undefined);
        let private = self
            .realm
            .get_property(target, ST_PRIVATE)
            .is_some_and(|v| self.realm.truthy(v));
        let obj = arg(0);
        let Some(h) = obj
            .as_handle()
            .map(Handle::from_raw)
            .filter(|_| self.is_object_value(obj))
        else {
            return Err(self.type_error("a decorator access function needs an object"));
        };
        match id {
            N_DEC_ACCESS_GET if private => self.dec_private_get(h, key),
            N_DEC_ACCESS_GET => {
                crate::nbvm::VmHost::get_member(self, obj, key).map_err(host_to_exec)
            }
            N_DEC_ACCESS_SET => {
                let v = arg(1);
                if private {
                    self.dec_private_set(h, key, v)?;
                } else {
                    crate::nbvm::VmHost::set_member(self, obj, key, v, true)
                        .map_err(host_to_exec)?;
                }
                Ok(NanBox::undefined())
            }
            _ => {
                let present = if private {
                    let k = self.dec_private_key(key);
                    self.realm.has_own(h, &k)
                } else {
                    let k = self.member_key(key);
                    self.has_property_proxied(h, &k)?
                };
                Ok(NanBox::boolean(present))
            }
        }
    }

    /// A private name's key string.
    fn dec_private_key(&self, key: NanBox) -> String {
        key.as_handle()
            .and_then(|h| self.realm.string_value(Handle::from_raw(h)))
            .unwrap_or_default()
    }

    /// The brand check of a private access through an access object.
    fn dec_private_brand(&mut self, h: Handle, k: &str) -> Result<(), ExecError> {
        if self.realm.has_own(h, k) {
            return Ok(());
        }
        let name = k.split('@').next().unwrap_or("").trim_start_matches('\0');
        Err(self.type_error(&alloc::format!(
            "Cannot access private member {name} from an object whose class did not declare it"
        )))
    }

    /// PrivateGet(obj, key) (as `crate::nbvm`'s `private_get`).
    fn dec_private_get(&mut self, h: Handle, key: NanBox) -> Result<NanBox, ExecError> {
        let k = self.dec_private_key(key);
        self.dec_private_brand(h, &k)?;
        if k.ends_with('a') {
            let g = self
                .realm
                .get_property(h, &alloc::format!("{k}:g"))
                .unwrap_or_else(NanBox::undefined);
            if g.as_handle().is_none() {
                return Err(self.type_error("'#' accessor was defined without a getter"));
            }
            return self.call_with_this(g, NanBox::handle(h.to_raw()), &[]);
        }
        Ok(self
            .realm
            .get_property(h, &k)
            .unwrap_or_else(NanBox::undefined))
    }

    /// PrivateSet(obj, key, v) (as `crate::nbvm`'s `private_set`).
    fn dec_private_set(&mut self, h: Handle, key: NanBox, v: NanBox) -> Result<(), ExecError> {
        let k = self.dec_private_key(key);
        self.dec_private_brand(h, &k)?;
        if k.ends_with('m') {
            return Err(self.type_error("Private method is not writable"));
        }
        if k.ends_with('a') {
            let st = self
                .realm
                .get_property(h, &alloc::format!("{k}:s"))
                .unwrap_or_else(NanBox::undefined);
            if st.as_handle().is_none() {
                return Err(self.type_error("'#' accessor was defined without a setter"));
            }
            self.call_with_this(st, NanBox::handle(h.to_raw()), &[v])?;
            return Ok(());
        }
        self.realm.set_hidden_property(h, &k, v);
        Ok(())
    }
}
