//! The native half of `node:repl` (`src/host/js/repl.js`): running one REPL
//! input as a global **Script** — so its top-level `let` / `const` /
//! `class` bindings join the global lexical environment and later inputs
//! see them, as in Node's REPL — and rewriting an input that uses
//! top-level `await` into one that runs in an async function while still
//! declaring its bindings globally.
//!
//! Installed on the registry's host object the first time `node:repl`
//! loads.

use crate::ast::{ArrayPatternElement, BindingTarget, Stmt, VarDeclKind};
use crate::heap::Handle;
use crate::nanbox::NanBox;
use crate::nbexec::{Ctx, ExecError};
use alloc::string::String;
use alloc::vec::Vec;

fn str_arg(cx: &mut Ctx<'_>, args: &[NanBox], i: usize) -> Result<String, NanBox> {
    cx.to_string(args.get(i).copied().unwrap_or(NanBox::undefined()))
}

/// `replRun(source, name, context)` — parses `source` as a Script and runs
/// it in the global scope (its stack frames show `name`): the main realm's,
/// or the `node:vm` context `context`'s when it is one (a REPL that does not
/// use the global); returns its completion value. A parse failure throws a
/// (main-realm) `SyntaxError` carrying `replStart` /
/// `replEnd` (the failure's byte span in `source`) and `replAtEnd`
/// (whether it is at the end of the input: more input may complete it).
fn repl_run(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let src = str_arg(cx, args, 0)?;
    let name = str_arg(cx, args, 1)?;
    let program = match crate::parser::Parser::parse_program(&src) {
        Ok(p) => p,
        Err(e) => return Err(syntax_error(cx, &e, &src)?),
    };
    // (Leaked: functions the input defines keep pointing into it.)
    let program: &'static crate::ast::Program =
        alloc::boxed::Box::leak(alloc::boxed::Box::new(program));
    let context = args
        .get(2)
        .copied()
        .filter(|v| cx.is_object(*v))
        .and_then(|v| v.as_handle());
    if let Some(h) = context {
        let interp = cx.interp_mut();
        let Some(realm) = interp.vm_context_realm(Handle::from_raw(h)) else {
            return Err(cx.type_error("repl: not a vm context"));
        };
        // (It holds no heap value across the run, which may collect.)
        return match interp.vm_run_script(program, &name, 0, Some(realm)) {
            Ok(v) => Ok(v),
            Err(ExecError::Throw(v)) => Err(v),
            Err(e) => Err(cx.interp_mut().exec_error_value(e)),
        };
    }
    let interp = cx.interp_mut();
    let pending = interp.script_origin.take();
    interp.set_script_name(&name);
    let r = interp.with_rooted_run(&[], |interp, collect| interp.run_script(program, collect));
    let interp = cx.interp_mut();
    interp.script_origin = pending;
    match r {
        Ok(v) => Ok(v),
        Err(ExecError::Throw(v)) => Err(v),
        Err(e) => Err(cx.interp_mut().exec_error_value(e)),
    }
}

/// The `SyntaxError` of the parse failure `e` of `src`, carrying
/// `replStart` / `replEnd` (its byte span) and `replAtEnd` (whether it is
/// at the end of the input).
fn syntax_error(cx: &mut Ctx<'_>, e: &crate::error::Error, src: &str) -> Result<NanBox, NanBox> {
    let msg = e.js_message(src.as_bytes());
    let g = cx.global();
    let ctor = cx.get(g, "SyntaxError")?;
    let m = cx.string(&msg);
    let err = cx.construct(ctor, &[m]).unwrap_or(m);
    if let Some(span) = e.span() {
        let at_end = span.start as usize >= src.trim_end().len();
        cx.set(err, "replStart", NanBox::number(f64::from(span.start)));
        cx.set(err, "replEnd", NanBox::number(f64::from(span.end)));
        cx.set(err, "replAtEnd", NanBox::boolean(at_end));
    }
    Ok(err)
}

/// Collects the names a binding target binds.
fn bound_names(t: &BindingTarget, out: &mut Vec<String>) {
    match t {
        BindingTarget::Ident(id) => out.push(String::from(&*id.name)),
        BindingTarget::Array(a) => {
            for el in &a.elements {
                match el {
                    ArrayPatternElement::Hole => {}
                    ArrayPatternElement::Item { target, .. }
                    | ArrayPatternElement::Rest { target, .. } => bound_names(target, out),
                }
            }
        }
        BindingTarget::Object(o) => {
            for p in &o.properties {
                bound_names(&p.value, out);
            }
            if let Some(r) = &o.rest {
                bound_names(r, out);
            }
        }
    }
}

/// The text of `src` between byte offsets `a` and `b`.
fn slice(src: &str, a: u32, b: u32) -> &str {
    src.get(a as usize..(b as usize).min(src.len()))
        .unwrap_or("")
}

/// `replAwait(source)` — when `source` is valid only with top-level
/// `await` (it parses as a module body with no `import` / `export`),
/// returns a Script that runs the input in an async arrow function and
/// evaluates to its promise, which resolves to `{ value }` (the value of
/// the input's last statement when that is an expression). The input's
/// text keeps its place on its lines (so stack positions are the input's,
/// shifted on the first line by what goes before it): a top-level
/// declaration becomes an assignment (`let x = await y` → `void (x =
/// await y)`; a class `C = class C {…};`), and a function declaration
/// moves after the call. The bindings are declared first, globally: `let`
/// for `let` / `const` / `class` (an awaited initializer cannot run before
/// its declaration), `var` for `var`.
///
/// Returns `null` when `source` has `import` / `export`, and the
/// `SyntaxError` (not thrown, shaped as `replRun`'s) when it does not parse
/// as a module body either.
fn repl_await(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let src = str_arg(cx, args, 0)?;
    let program = match crate::parser::Parser::parse_module(&src) {
        Ok(p) => p,
        Err(e) => return syntax_error(cx, &e, &src),
    };
    let mut lets: Vec<String> = Vec::new();
    let mut vars: Vec<String> = Vec::new();
    let mut hoisted = String::new();
    let mut body = String::from("(async () => { ");
    let mut cursor = 0u32;
    let last = program.body.len().saturating_sub(1);
    for (i, st) in program.body.iter().enumerate() {
        let span = st.span();
        match st {
            Stmt::Import(_) | Stmt::Export(_) => return Ok(NanBox::null()),
            Stmt::Var(d) if !matches!(d.kind, VarDeclKind::Using | VarDeclKind::AwaitUsing) => {
                body.push_str(slice(&src, cursor, span.start));
                let names = if d.kind == VarDeclKind::Var {
                    &mut vars
                } else {
                    &mut lets
                };
                let mut parts: Vec<String> = Vec::new();
                for decl in &d.declarations {
                    bound_names(&decl.target, names);
                    if decl.init.is_some() {
                        let text = slice(&src, decl.span.start, decl.span.end);
                        parts.push(alloc::format!("({text})"));
                    }
                }
                // `void (x = 1)`, `void ((x = 1), (y = 2))`.
                match parts.as_slice() {
                    [] => {}
                    [one] => {
                        body.push_str("void ");
                        body.push_str(one);
                    }
                    many => {
                        body.push_str("void (");
                        body.push_str(&many.join(", "));
                        body.push(')');
                    }
                }
                if slice(&src, span.start, span.end).ends_with(';') {
                    body.push(';');
                }
                cursor = span.end;
            }
            Stmt::Function(f) => {
                body.push_str(slice(&src, cursor, span.start));
                hoisted.push_str(slice(&src, f.span.start, f.span.end));
                hoisted.push(' ');
                cursor = span.end;
            }
            Stmt::Class(c) if c.id.is_some() => {
                body.push_str(slice(&src, cursor, span.start));
                let name = c.id.as_ref().map_or("", |id| &*id.name);
                lets.push(String::from(name));
                body.push_str(name);
                body.push_str(" = ");
                body.push_str(slice(&src, span.start, span.end));
                body.push(';');
                cursor = span.end;
            }
            // (Its own span may leave out parentheses around it: the rest of
            // the input is the statement.)
            Stmt::Expr { .. } if i == last => {
                let rest = slice(&src, cursor, src.len() as u32);
                let text = rest.trim_end();
                let text = text.strip_suffix(';').unwrap_or(text);
                let lead = text.len()
                    - text
                        .trim_start_matches(|c: char| c.is_whitespace() || c == ';')
                        .len();
                body.push_str(&text[..lead]);
                body.push_str("return { value: (");
                body.push_str(&text[lead..]);
                body.push_str("\n) }");
                cursor = src.len() as u32;
            }
            _ => {
                body.push_str(slice(&src, cursor, span.end));
                cursor = span.end;
            }
        }
    }
    body.push_str(slice(&src, cursor, src.len() as u32));
    body.push_str("\n})()");
    // (The declarations go first on the input's first line, as Node puts
    // them.)
    let mut out = String::new();
    if !lets.is_empty() {
        out.push_str("let ");
        out.push_str(&lets.join(", "));
        out.push_str("; ");
    }
    if !vars.is_empty() {
        out.push_str("var ");
        out.push_str(&vars.join(", "));
        out.push_str("; ");
    }
    out.push_str(&body);
    // (Function declarations hoist; after the call, the script's completion
    // value stays its promise.)
    if !hoisted.is_empty() {
        out.push_str(";\n");
        out.push_str(&hoisted);
    }
    Ok(cx.string(&out))
}

/// Adds the REPL primitives to the registry's host object `h`.
pub(super) fn install(cx: &mut Ctx<'_>, h: Handle) {
    let h = NanBox::handle(h.to_raw());
    let run = cx.register_rooted_fn("replRun", 3, false, |cx, _t, args| repl_run(cx, args));
    cx.set(h, "replRun", run);
    let aw = cx.register_fn("replAwait", 1, |cx, _t, args| repl_await(cx, args));
    cx.set(h, "replAwait", aw);
}
