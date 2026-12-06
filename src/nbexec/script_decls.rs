//! A Script's declaration lists — what `GlobalDeclarationInstantiation`
//! reads from its AST — as data ([`ScriptDecls`]), so a compiled script can
//! be instantiated without its AST: the hosted script artifact
//! ([`crate::artifact::script`]) carries them next to the function table, and
//! `Interp::run_compiled` instantiates the globals from them exactly as
//! `Interp::run` does from the parsed program.
//!
//! [`DeclLists`] is the one shape both paths feed the interpreter's
//! declaration instantiation: borrowed from the AST for a parsed body, or
//! from a [`ScriptDecls`].

use super::{
    collect_block_function_names, collect_lexical_names, collect_var_names,
    unwrap_exported_function, unwrap_labelled,
};
use crate::ast::Stmt;
use crate::common::Span;
use alloc::string::String;
use alloc::vec::Vec;

/// A body's declaration lists, borrowed (see the module docs).
pub(crate) struct DeclLists<'a> {
    /// Top-level `let` / `const` / `class` names (LexicallyDeclaredNames).
    pub(crate) lexical: Vec<&'a str>,
    /// `var` names, nested ones included (VarDeclaredNames).
    pub(crate) vars: Vec<&'a str>,
    /// Top-level function declaration names as the global checks see them
    /// (source order, repeats kept, an `export` wrapper peeled).
    pub(crate) check_fns: Vec<&'a str>,
    /// The functions to initialize: each name once, placed by its *last*
    /// declaration (labels and `export` wrappers peeled).
    pub(crate) fns: Vec<&'a str>,
    /// Annex B.3.3 block-level function candidates (sloppy code only).
    pub(crate) block_fns: Vec<(&'a str, Span)>,
}

impl<'a> DeclLists<'a> {
    /// The lists of the statement list `stmts` of a body whose strictness is
    /// `strict` (strict code has no Annex B block-function candidates).
    pub(crate) fn of_script(stmts: &'a [Stmt], strict: bool) -> Self {
        let mut lexical = Vec::new();
        collect_lexical_names(stmts, &mut lexical);
        let mut vars = Vec::new();
        collect_var_names(stmts, &mut vars);
        let mut check_fns = Vec::new();
        for stmt in stmts {
            if let Stmt::Function(func) = unwrap_exported_function(stmt)
                && let Some(id) = &func.id
            {
                check_fns.push(&*id.name);
            }
        }
        let mut fns = Vec::new();
        let mut seen = alloc::collections::BTreeSet::new();
        for stmt in stmts.iter().rev() {
            if let Stmt::Function(func) = unwrap_labelled(unwrap_exported_function(stmt))
                && let Some(id) = &func.id
                && seen.insert(&*id.name)
            {
                fns.push(&*id.name);
            }
        }
        fns.reverse();
        let mut block_fns = Vec::new();
        if !strict {
            collect_block_function_names(stmts, &mut block_fns);
        }
        DeclLists {
            lexical,
            vars,
            check_fns,
            fns,
            block_fns,
        }
    }
}

/// A Script's declaration lists, owned: everything the interpreter's
/// `GlobalDeclarationInstantiation` needs from the script's AST (see the
/// module docs). Made by [`ScriptDecls::of`]; serialized by the hosted script
/// artifact ([`crate::artifact::script`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScriptDecls {
    /// The script opens with a `"use strict"` directive.
    pub strict: bool,
    /// Top-level `let` / `const` / `class` names.
    pub lexical: Vec<String>,
    /// `var` names (nested ones included).
    pub vars: Vec<String>,
    /// Top-level function names in source order (repeats kept), for the
    /// early redeclaration checks.
    pub check_fns: Vec<String>,
    /// The functions to initialize, each once, in binding-creation order.
    pub fns: Vec<String>,
    /// Annex B.3.3 block-level function candidates: name and the source span
    /// of the declaration (`start`, `end`), which the compiled code's
    /// Annex B update names it by.
    pub block_fns: Vec<(String, u32, u32)>,
}

impl ScriptDecls {
    /// The declaration lists of the parsed Script `program`.
    #[must_use]
    pub fn of(program: &crate::ast::Program) -> Self {
        let strict = super::has_use_strict(&program.body);
        let l = DeclLists::of_script(&program.body, strict);
        let own = |v: &[&str]| v.iter().map(|s| String::from(*s)).collect();
        ScriptDecls {
            strict,
            lexical: own(&l.lexical),
            vars: own(&l.vars),
            check_fns: own(&l.check_fns),
            fns: own(&l.fns),
            block_fns: l
                .block_fns
                .iter()
                .map(|(n, sp)| (String::from(*n), sp.start, sp.end))
                .collect(),
        }
    }

    /// The borrowed form the interpreter instantiates from.
    pub(crate) fn lists(&self) -> DeclLists<'_> {
        fn b(v: &[String]) -> Vec<&str> {
            v.iter().map(String::as_str).collect()
        }
        DeclLists {
            lexical: b(&self.lexical),
            vars: b(&self.vars),
            check_fns: b(&self.check_fns),
            fns: b(&self.fns),
            block_fns: if self.strict {
                Vec::new()
            } else {
                self.block_fns
                    .iter()
                    .map(|(n, start, end)| {
                        (
                            n.as_str(),
                            Span {
                                start: *start,
                                end: *end,
                            },
                        )
                    })
                    .collect()
            },
        }
    }
}
