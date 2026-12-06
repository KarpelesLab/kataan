//! The compiler half of decorators (the TC39 decorators proposal, with
//! decorator metadata): the parts of a decorated class's
//! ClassDefinitionEvaluation that `Compiler::class_value` delegates here.
//!
//! An undecorated class never reaches this module and compiles exactly as
//! before. For a decorated one, `class_value`:
//!
//! 1. evaluates the class's decorators before the class scope exists, then,
//!    in the class scope, each element's decorators ahead of its key
//!    ([`Compiler::decorator_values`]);
//! 2. records every public method / getter / setter and every decorated
//!    element as a [`DecEl`] instead of defining it on the spot;
//! 3. after the last element, makes the metadata object and runs the
//!    application phase ([`Compiler::dec_apply_elements`]): static non-field
//!    elements, instance non-field elements, static fields, instance fields,
//!    each group in source order, a decorated element's decorators applied
//!    (the last-written first) right before it is defined;
//! 4. applies the class decorators, installs `Symbol.metadata`, binds the
//!    class name to the result, runs the static methods' extra initializers,
//!    the static elements against the decorated class, and the class's extra
//!    initializers.
//!
//! A field's (or auto-accessor's) decorator-returned initializers and its
//! extra initializers live in two hidden cells of the class scope, which the
//! field's definition reads (`emit_field_defs`). The instance methods' extra
//! initializers live in [`DEC_INSTANCE_EXTRAS`], run at the start of
//! InitializeInstanceElements after the private methods.
//!
//! The runtime steps are [`Op::Decorator`]s, carried out by the host
//! ([`VmHost::decorator_op`]): a decorated class compiles only for a hosted
//! run.

use super::*;
use crate::ast::Decorator;

/// The hidden cell holding the instance methods' / getters' / setters' extra
/// initializers (`addInitializer` of their decorators).
pub(super) const DEC_INSTANCE_EXTRAS: &str = "\0decix";

/// A function of an auto-accessor: a register (public) or the hidden cell a
/// private accessor's half lives in.
pub(super) enum DecFn {
    Reg(Reg),
    Cell(String),
}

/// A class element of a decorated class, defined (and decorated) in the
/// application phase.
pub(super) enum DecEl {
    /// A public method (`kind` 0), getter (1) or setter (2): its key and
    /// closure, already evaluated.
    Method {
        is_static: bool,
        kind: u8,
        key: Reg,
        func: Reg,
        decs: Vec<(Reg, Reg)>,
    },
    /// A decorated private method / getter / setter, whose hidden cell takes
    /// the decorated function.
    PrivateMethod {
        is_static: bool,
        kind: u8,
        key: Reg,
        cell: String,
        decs: Vec<(Reg, Reg)>,
    },
    /// A decorated `accessor`: `key` is its property key or private name;
    /// `inits` / `extras` name the hidden cells of its backing field's
    /// initializers and extra initializers.
    Accessor {
        is_static: bool,
        private: bool,
        key: Reg,
        get: DecFn,
        set: Option<DecFn>,
        decs: Vec<(Reg, Reg)>,
        inits: String,
        extras: String,
    },
    /// A decorated field (`private`: `key` is a private name).
    Field {
        is_static: bool,
        private: bool,
        key: Reg,
        decs: Vec<(Reg, Reg)>,
        inits: String,
        extras: String,
    },
}

impl DecEl {
    fn is_static(&self) -> bool {
        match self {
            DecEl::Method { is_static, .. }
            | DecEl::PrivateMethod { is_static, .. }
            | DecEl::Accessor { is_static, .. }
            | DecEl::Field { is_static, .. } => *is_static,
        }
    }

    fn is_field(&self) -> bool {
        matches!(self, DecEl::Field { .. })
    }
}

impl Compiler {
    /// DecoratorListEvaluation: each decorator's value and the receiver it is
    /// called with — a member expression's base object (also inside the
    /// parentheses of `@(a.b)`, as for a call), else `undefined` — in source
    /// order.
    pub(super) fn decorator_values(
        &mut self,
        decs: &[Decorator],
    ) -> Result<Vec<(Reg, Reg)>, CompileError> {
        let mut out = Vec::with_capacity(decs.len());
        for d in decs {
            out.push(match &d.expr {
                Expr::Member {
                    object,
                    property,
                    optional: false,
                    ..
                } if !matches!(&**object, Expr::Super(_)) => {
                    let recv = self.expr(object)?;
                    (self.member_read(recv, property)?, recv)
                }
                e => {
                    let f = self.expr(e)?;
                    (f, self.constant(NanBox::undefined())?)
                }
            });
        }
        Ok(out)
    }

    /// A fresh empty internal list.
    pub(super) fn dec_new_list(&mut self) -> Reg {
        let r = self.alloc();
        self.ops.push(Op::NewArray { dst: r, len: 0 });
        r
    }

    /// Binds the hidden cell `name` to a fresh empty list.
    pub(super) fn dec_bind_list(&mut self, name: &str) -> Result<(), CompileError> {
        let b = self.bind_hidden_cell(name, false, false)?;
        let l = self.dec_new_list();
        self.write_var(b, l);
        Ok(())
    }

    /// Writes `v` into the hidden cell `name`.
    fn dec_write_cell(&mut self, name: &str, v: Reg) -> Result<(), CompileError> {
        let b = self
            .lookup(name)
            .ok_or(CompileError::Unsupported("decorator cell"))?;
        self.write_var(b, v);
        Ok(())
    }

    /// One [`DEC_APPLY`] step: `decs` (source order) applied, last first, to
    /// `value`; returns the step's result register.
    pub(super) fn dec_apply_op(
        &mut self,
        flags: u8,
        value: Reg,
        key: Reg,
        decs: &[(Reg, Reg)],
        meta: Reg,
        extras: Reg,
    ) -> Reg {
        let elems: Vec<Reg> = decs.iter().rev().flat_map(|&(d, r)| [d, r]).collect();
        let list = self.alloc();
        self.ops.push(Op::NewArrayFrom { dst: list, elems });
        let dst = self.alloc();
        self.ops.push(Op::Decorator {
            mode: DEC_APPLY,
            flags,
            dst,
            args: alloc::vec![value, key, list, meta, extras],
        });
        dst
    }

    /// A [`Op::Decorator`] step other than [`DEC_APPLY`].
    pub(super) fn dec_step(&mut self, mode: u8, args: Vec<Reg>) -> Reg {
        let dst = self.alloc();
        self.ops.push(Op::Decorator {
            mode,
            flags: 0,
            dst,
            args,
        });
        dst
    }

    /// SetFunctionName of the method `func` from its key (as its definition
    /// would name it), on a scratch object: a decorator sees the named
    /// function, and the decorated one is defined without renaming.
    fn dec_name_method(&mut self, key: Reg, func: Reg, kind: u8) {
        let scratch = self.alloc();
        self.ops.push(Op::NewObject { dst: scratch });
        self.ops.push(Op::DefineMethod {
            obj: scratch,
            key,
            func,
            kind,
        });
    }

    /// `out[i]` of an internal array.
    fn dec_elem(&mut self, out: Reg, i: f64) -> Result<Reg, CompileError> {
        let idx = self.constant(NanBox::number(i))?;
        let dst = self.alloc();
        self.ops.push(Op::GetElem {
            dst,
            arr: out,
            index: idx,
        });
        Ok(dst)
    }

    /// The application phase over the recorded elements: static non-fields,
    /// instance non-fields, static fields, instance fields (ClassDefinitionEvaluation
    /// of the proposal), defining each method / accessor on `f` (static) or
    /// `proto` once its decorators ran.
    pub(super) fn dec_apply_elements(
        &mut self,
        els: &[DecEl],
        f: Reg,
        proto: Reg,
        meta: Reg,
        static_extras: Reg,
    ) -> Result<(), CompileError> {
        for (want_static, want_field) in
            [(true, false), (false, false), (true, true), (false, true)]
        {
            for el in els
                .iter()
                .filter(|e| e.is_static() == want_static && e.is_field() == want_field)
            {
                self.dec_apply_element(el, f, proto, meta, static_extras)?;
            }
        }
        Ok(())
    }

    fn dec_apply_element(
        &mut self,
        el: &DecEl,
        f: Reg,
        proto: Reg,
        meta: Reg,
        static_extras: Reg,
    ) -> Result<(), CompileError> {
        let static_flag = |s: bool| if s { DF_STATIC } else { 0 };
        let method_extras = |c: &mut Compiler, s: bool| -> Result<Reg, CompileError> {
            if s {
                Ok(static_extras)
            } else {
                c.read_hidden(DEC_INSTANCE_EXTRAS)
            }
        };
        let kind_of = |k: u8| match k {
            1 => DK_GETTER,
            2 => DK_SETTER,
            _ => DK_METHOD,
        };
        match el {
            DecEl::Method {
                is_static,
                kind,
                key,
                func,
                decs,
            } => {
                let obj = if *is_static { f } else { proto };
                if decs.is_empty() {
                    self.ops.push(Op::DefineMethod {
                        obj,
                        key: *key,
                        func: *func,
                        kind: *kind,
                    });
                    return Ok(());
                }
                self.dec_name_method(*key, *func, *kind);
                let extras = method_extras(self, *is_static)?;
                let v = self.dec_apply_op(
                    kind_of(*kind) | static_flag(*is_static),
                    *func,
                    *key,
                    decs,
                    meta,
                    extras,
                );
                self.ops.push(Op::DefineMethod {
                    obj,
                    key: *key,
                    func: v,
                    kind: *kind | DEFINE_KEEP_NAME,
                });
            }
            DecEl::PrivateMethod {
                is_static,
                kind,
                key,
                cell,
                decs,
            } => {
                let cur = self.read_hidden(cell)?;
                let extras = method_extras(self, *is_static)?;
                let v = self.dec_apply_op(
                    kind_of(*kind) | static_flag(*is_static) | DF_PRIVATE,
                    cur,
                    *key,
                    decs,
                    meta,
                    extras,
                );
                self.dec_write_cell(cell, v)?;
            }
            DecEl::Accessor {
                is_static,
                private,
                key,
                get,
                set,
                decs,
                inits,
                extras,
            } => {
                let read = |c: &mut Compiler, x: &DecFn| -> Result<Reg, CompileError> {
                    match x {
                        DecFn::Reg(r) => Ok(*r),
                        DecFn::Cell(n) => c.read_hidden(n),
                    }
                };
                let g = read(self, get)?;
                let s = match set {
                    Some(x) => read(self, x)?,
                    None => self.constant(NanBox::undefined())?,
                };
                if !*private {
                    self.dec_name_method(*key, g, 1);
                    self.dec_name_method(*key, s, 2);
                }
                let pair = self.alloc();
                self.ops.push(Op::NewArrayFrom {
                    dst: pair,
                    elems: alloc::vec![g, s],
                });
                let ex = self.read_hidden(extras)?;
                let flags =
                    DK_ACCESSOR | static_flag(*is_static) | if *private { DF_PRIVATE } else { 0 };
                let out = self.dec_apply_op(flags, pair, *key, decs, meta, ex);
                let ng = self.dec_elem(out, 0.0)?;
                let ns = self.dec_elem(out, 1.0)?;
                let ni = self.dec_elem(out, 2.0)?;
                self.dec_write_cell(inits, ni)?;
                match (get, set) {
                    (DecFn::Cell(gc), Some(DecFn::Cell(sc))) => {
                        self.dec_write_cell(gc, ng)?;
                        self.dec_write_cell(sc, ns)?;
                    }
                    _ => {
                        let obj = if *is_static { f } else { proto };
                        for (func, kind) in [(ng, 1), (ns, 2)] {
                            self.ops.push(Op::DefineMethod {
                                obj,
                                key: *key,
                                func,
                                kind: kind | DEFINE_KEEP_NAME,
                            });
                        }
                    }
                }
            }
            DecEl::Field {
                is_static,
                private,
                key,
                decs,
                inits,
                extras,
            } => {
                let u = self.constant(NanBox::undefined())?;
                let ex = self.read_hidden(extras)?;
                let flags =
                    DK_FIELD | static_flag(*is_static) | if *private { DF_PRIVATE } else { 0 };
                let out = self.dec_apply_op(flags, u, *key, decs, meta, ex);
                self.dec_write_cell(inits, out)?;
            }
        }
        Ok(())
    }

    /// A decorated field's definition steps around its value `v` (in a field
    /// initializer function, `this` the receiver): the decorators'
    /// initializers fold over `v`; returns the value to define.
    pub(super) fn dec_field_value(&mut self, inits: &str, v: Reg) -> Result<Reg, CompileError> {
        let list = self.read_hidden(inits)?;
        let this = self.this_reg;
        Ok(self.dec_step(DEC_RUN_CHAIN, alloc::vec![list, this, v]))
    }

    /// After a decorated field's definition: its extra initializers.
    pub(super) fn dec_field_extras(&mut self, extras: &str) -> Result<(), CompileError> {
        let list = self.read_hidden(extras)?;
        let this = self.this_reg;
        self.dec_step(DEC_RUN_EXTRA, alloc::vec![list, this]);
        Ok(())
    }

    /// A decorated field's definition in a field initializer function (its
    /// `dec` cells set): the value (named as an undecorated field's), the
    /// decorators' initializers folded over it, the definition on `this`,
    /// then the field's extra initializers.
    pub(super) fn emit_decorated_field_def(
        &mut self,
        fd: &FieldDef<'_>,
        inits: &str,
        extras: &str,
    ) -> Result<(), CompileError> {
        let this = self.this_reg;
        match &fd.key {
            FieldKey::Private(n) => {
                let key = self.read_hidden(n)?;
                let v = match fd.init {
                    Some(e) => {
                        let nm = alloc::format!("#{}", n.trim_start_matches("\0#"));
                        self.named_field_value(e, &nm)?
                    }
                    None => self.constant(NanBox::undefined())?,
                };
                let v = self.dec_field_value(inits, v)?;
                self.ops.push(Op::PrivateDefine {
                    obj: this,
                    key,
                    src: v,
                    cache: Default::default(),
                });
            }
            FieldKey::Static(k) => {
                let v = match fd.init {
                    Some(e) => self.named_field_value(e, k)?,
                    None => self.constant(NanBox::undefined())?,
                };
                let v = self.dec_field_value(inits, v)?;
                let key = self.key_constant(k);
                self.ops.push(Op::DefineData {
                    obj: this,
                    key,
                    src: v,
                    attrs: 7,
                    cache: Default::default(),
                });
            }
            FieldKey::Hidden(n) => {
                let key = self.read_hidden(n)?;
                let v = match fd.init {
                    Some(e) if is_anonymous_fn_def(e) => {
                        let (v, named) = self.expr_named_by_key(e, key)?;
                        if named {
                            self.dec_name_method(key, v, 0);
                        }
                        v
                    }
                    Some(e) => self.expr(e)?,
                    None => self.constant(NanBox::undefined())?,
                };
                let v = self.dec_field_value(inits, v)?;
                self.ops.push(Op::DefineData {
                    obj: this,
                    key,
                    src: v,
                    attrs: 7,
                    cache: Default::default(),
                });
            }
            _ => return Err(CompileError::Unsupported("decorated class element")),
        }
        self.dec_field_extras(extras)
    }
}
