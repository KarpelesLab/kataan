//! Class declaration/expression nodes.

use super::{Expr, Function, Ident, PropertyKey, Stmt};
use crate::common::Span;
use alloc::boxed::Box;
use alloc::vec::Vec;

/// A class declaration or expression.
#[derive(Clone, Debug, PartialEq)]
pub struct Class {
    /// The class name (required for declarations, optional for expressions).
    pub id: Option<Ident>,
    /// The `extends` superclass expression, if any.
    pub super_class: Option<Box<Expr>>,
    /// The class body members.
    pub body: Vec<ClassMember>,
    /// The class's own `@decorator`s, in source order (empty for the
    /// overwhelmingly common undecorated class).
    pub decorators: Vec<Decorator>,
    /// The span of the whole class.
    pub span: Span,
}

impl Class {
    /// Whether the class or any of its elements is decorated.
    #[must_use]
    pub fn has_decorators(&self) -> bool {
        !self.decorators.is_empty()
            || self.body.iter().any(|m| match m {
                ClassMember::Method(m) => !m.decorators.is_empty(),
                ClassMember::Field(f) => !f.decorators.is_empty(),
                ClassMember::StaticBlock { .. } => false,
            })
    }
}

/// One `@decorator` of a class or class element (the decorators proposal).
///
/// `expr` is the decorator's expression: an identifier, a member chain
/// (`a.b.#c`), a call of either (`a.b(1)`), or a parenthesized expression.
/// A member chain (also inside parentheses) is called with its base object as
/// `this`, as a method call would be; any other form with `undefined`.
#[derive(Clone, Debug, PartialEq)]
pub struct Decorator {
    /// The decorator expression.
    pub expr: Expr,
    /// The span from `@` to the end of the expression.
    pub span: Span,
}

/// Which half of an `accessor` auto-accessor's desugaring a
/// [`ClassMethod`] is (see the parser's `desugar_auto_accessor`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum AutoAccessor {
    /// An ordinary method, getter or setter written in the source.
    #[default]
    No,
    /// The generated getter (it carries the accessor's decorators).
    Getter,
    /// The generated setter.
    Setter,
}

/// A member of a [`Class`] body.
#[derive(Clone, Debug, PartialEq)]
#[allow(missing_docs)]
pub enum ClassMember {
    /// A method, getter, setter, or constructor.
    Method(ClassMethod),
    /// A field (instance or static), with an optional initializer.
    Field(ClassField),
    /// A `static { … }` initialization block.
    StaticBlock { body: Vec<Stmt>, span: Span },
}

/// A method-like class member.
#[derive(Clone, Debug, PartialEq)]
pub struct ClassMethod {
    /// The method key (identifier name, string/number literal, computed, or
    /// private name).
    pub key: PropertyKey,
    /// What kind of method this is.
    pub kind: MethodKind,
    /// The method's function (parameters, body, async/generator flags).
    pub value: Function,
    /// Whether this is a `static` method.
    pub is_static: bool,
    /// The member's decorators, in source order. For an auto-accessor they
    /// sit on its generated getter.
    pub decorators: Vec<Decorator>,
    /// Whether this is half of an auto-accessor's desugaring.
    pub auto_accessor: AutoAccessor,
    /// The span of the member.
    pub span: Span,
}

/// A class field declaration.
#[derive(Clone, Debug, PartialEq)]
pub struct ClassField {
    /// The field key.
    pub key: PropertyKey,
    /// The initializer expression, if any.
    pub value: Option<Expr>,
    /// Whether this is a `static` field.
    pub is_static: bool,
    /// The field's decorators, in source order (always empty for an
    /// auto-accessor's backing field: they sit on its getter).
    pub decorators: Vec<Decorator>,
    /// Whether this is an auto-accessor's private backing field.
    pub auto_accessor: bool,
    /// The span of the member.
    pub span: Span,
}

/// The kind of a [`ClassMethod`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(missing_docs)]
pub enum MethodKind {
    /// An ordinary method.
    Method,
    /// A getter (`get x() { … }`).
    Get,
    /// A setter (`set x(v) { … }`).
    Set,
    /// The `constructor`.
    Constructor,
}
