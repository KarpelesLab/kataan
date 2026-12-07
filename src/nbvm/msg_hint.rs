//! Engine error messages that name the expression at fault, as V8's do:
//! `o.nope is not a function`, `fn(...) is not a function`, `o.a is not
//! iterable`, `Cannot destructure property 'a' of 'u' as it is undefined.`.
//!
//! The compiler notes, for the ops of a call, a `new`, an iteration or a
//! destructuring check, the source text of the expression the message names
//! ([`MsgHint`], kept per function with its positions). The error itself is
//! made by whatever runs the op — the host's call, its iterator protocol —
//! in the plain form it has always had (`nope is not a function`, `object is
//! not iterable (cannot read property Symbol(Symbol.iterator))`). When an
//! engine-thrown error unwinds through the op that raised it (the moment its
//! stack position is filled in, `Realm::patch_stack_site`), [`fix_message`]
//! rewrites the message from the innermost hint around that op — only when
//! the message is exactly the plain form that op makes for that failure, so
//! an error a built-in raised for some other reason keeps its own.
//!
//! The text is rendered from the syntax tree (not copied from the source):
//! names and member paths as written (a string-literal key as a dotted one),
//! a call as `f(...)`, literals as values, operators parenthesized with
//! spaces, a comma expression as `(a , b)`, and anything else (a function,
//! a `new`, a conditional's parts) as `(intermediate value)`.
//!
//! Pure, safe `alloc`-only Rust; nothing here is on an execution path but an
//! engine-thrown error's unwinding.

use crate::ast::{ArrayElement, Expr, PropertyKey};
use crate::heap::Handle;
use crate::nanbox::NanBox;
use crate::realm::Realm;
use alloc::boxed::Box;
use alloc::string::String;

/// What failure of the hinted ops a hint names the expression of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum HintKind {
    /// A call whose callee is not callable: `<text> is not a function`.
    Call = 0,
    /// A `new` whose callee is not a constructor: `<text> is not a
    /// constructor`.
    Construct = 1,
    /// Iterating a value that is not iterable: `<text> is not iterable`.
    Iterate = 2,
    /// Iterating a call's result that is not iterable: `<text> is not a
    /// function or its return value is not iterable` (the text is the
    /// callee's).
    IterateCall = 3,
    /// An object pattern's check of a nullish value: `Cannot destructure
    /// property '<key>' of '<text>' as it is undefined.` (`Cannot destructure
    /// '<text>' …` without a key).
    Destructure = 4,
    /// A lexical binding read before its initialization: `Cannot access
    /// '<text>' before initialization` (a derived constructor's `this`:
    /// `Must call super constructor …`).
    Tdz = 5,
    /// A call's spread argument that is not iterable: `<text> is not
    /// iterable (cannot read property undefined)` for a nullish one, else
    /// `Spread syntax requires ...iterable[Symbol.iterator] to be a
    /// function`.
    SpreadArg = 6,
}

impl HintKind {
    /// The kind a codec byte names.
    #[must_use]
    pub fn from_u8(b: u8) -> Option<Self> {
        Some(match b {
            0 => Self::Call,
            1 => Self::Construct,
            2 => Self::Iterate,
            3 => Self::IterateCall,
            4 => Self::Destructure,
            5 => Self::Tdz,
            6 => Self::SpreadArg,
            _ => return None,
        })
    }
}

/// The expression text a failure of the ops `start..end` names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MsgHint {
    /// The first op.
    pub start: u32,
    /// One past the last op.
    pub end: u32,
    /// Which failure.
    pub kind: HintKind,
    /// The expression's text (empty: none, the value's description is used).
    pub text: Box<str>,
    /// What the plain message names: a member callee's key, an identifier
    /// callee's name (empty when none); a destructuring pattern's first key
    /// (empty when it has none to name).
    pub key: Box<str>,
}

/// A function's hints, ordered by `start`.
pub type Hints = alloc::rc::Rc<[MsgHint]>;

/// The longest text a message quotes.
const TEXT_MAX: usize = 200;

/// What V8 prints for a subexpression it does not render.
const INTERMEDIATE: &str = "(intermediate value)";

/// The text of `e` as a message names it (`None` when it is too long or too
/// deep to render).
#[must_use]
pub fn expr_text(e: &Expr) -> Option<Box<str>> {
    let mut s = String::new();
    (print(e, &mut s, 0) && s.len() <= TEXT_MAX).then(|| s.into_boxed_str())
}

/// The key a call's plain message names for callee `e` (a member's static
/// key, an identifier's name), and its text.
#[must_use]
pub fn callee_hint(e: &Expr) -> Option<(Box<str>, Box<str>)> {
    let key: Box<str> = match strip(e) {
        Expr::Ident(id) => id.name.clone(),
        Expr::Member { property, .. } => match property {
            PropertyKey::Ident(k) | PropertyKey::Str(k) => k.clone(),
            PropertyKey::Computed(k) => match &**k {
                Expr::Str { value, .. } => String::from_utf8_lossy(value).into(),
                Expr::Number { value, .. } => crate::realm::js_number_string(*value).into(),
                _ => Box::from(""),
            },
            PropertyKey::Private(k) => alloc::format!("#{k}").into(),
            PropertyKey::Number(n) => crate::realm::js_number_string(*n).into(),
        },
        _ => Box::from(""),
    };
    Some((expr_text(e)?, key))
}

/// `e` without an optional-chain boundary.
fn strip(e: &Expr) -> &Expr {
    match e {
        Expr::OptChain { expr, .. } => strip(expr),
        other => other,
    }
}

fn print(e: &Expr, out: &mut String, depth: usize) -> bool {
    if depth > 16 || out.len() > TEXT_MAX {
        return false;
    }
    match e {
        Expr::Ident(id) => out.push_str(&id.name),
        Expr::This(_) => out.push_str("this"),
        Expr::Null(_) => out.push_str("null"),
        Expr::Bool { value, .. } => out.push_str(if *value { "true" } else { "false" }),
        Expr::Number { value, .. } => crate::realm::push_js_number(out, *value),
        Expr::Str { value, .. } => {
            out.push('"');
            out.push_str(&String::from_utf8_lossy(value));
            out.push('"');
        }
        Expr::Template(t) if t.expressions.is_empty() => {
            out.push('"');
            if let Some(c) = t.quasis.first().and_then(|q| q.cooked.as_deref()) {
                out.push_str(&String::from_utf8_lossy(c));
            }
            out.push('"');
        }
        Expr::Regex { pattern, flags, .. } => {
            out.push('/');
            out.push_str(&String::from_utf8_lossy(pattern));
            out.push('/');
            out.push_str(flags);
        }
        Expr::Array { elements, .. } => {
            out.push('[');
            for (i, el) in elements.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                match el {
                    ArrayElement::Hole => {}
                    ArrayElement::Item(x) => {
                        if !print(x, out, depth + 1) {
                            return false;
                        }
                    }
                    ArrayElement::Spread(x) => {
                        out.push_str("...");
                        if !print(x, out, depth + 1) {
                            return false;
                        }
                    }
                }
            }
            out.push(']');
        }
        Expr::Object { members, .. } => {
            out.push_str(if members.is_empty() {
                "{}"
            } else {
                "{(intermediate value)}"
            });
        }
        Expr::Member {
            object,
            property,
            optional,
            ..
        } => {
            if matches!(&**object, Expr::Super(_)) {
                out.push_str(INTERMEDIATE);
            } else if !print(object, out, depth + 1) {
                return false;
            }
            let dot = if *optional { "?." } else { "." };
            match property {
                PropertyKey::Ident(k) | PropertyKey::Str(k) => {
                    out.push_str(dot);
                    out.push_str(k);
                }
                PropertyKey::Private(k) => {
                    out.push_str(dot);
                    out.push('#');
                    out.push_str(k);
                }
                PropertyKey::Number(n) => {
                    out.push('[');
                    crate::realm::push_js_number(out, *n);
                    out.push(']');
                }
                PropertyKey::Computed(k) => {
                    if let Expr::Str { value, .. } = &**k {
                        out.push_str(dot);
                        out.push_str(&String::from_utf8_lossy(value));
                    } else {
                        out.push_str(if *optional { "?.[" } else { "[" });
                        if !print(k, out, depth + 1) {
                            return false;
                        }
                        out.push(']');
                    }
                }
            }
        }
        Expr::OptChain { expr, .. } => return print(expr, out, depth),
        Expr::Call { callee, .. } => {
            if !print(callee, out, depth + 1) {
                return false;
            }
            out.push_str("(...)");
        }
        Expr::Sequence { expressions, .. } => {
            out.push('(');
            for (i, x) in expressions.iter().enumerate() {
                if i > 0 {
                    out.push_str(" , ");
                }
                if !print(x, out, depth + 1) {
                    return false;
                }
            }
            out.push(')');
        }
        Expr::Binary {
            op, left, right, ..
        } => {
            // (Two number literals: the value, as the parser folds them.)
            if let (Expr::Number { value: a, .. }, Expr::Number { value: b, .. }) =
                (&**left, &**right)
                && let Some(v) = fold(op.as_str(), *a, *b)
            {
                crate::realm::push_js_number(out, v);
                return true;
            }
            return infix(left, op.as_str(), right, out, depth);
        }
        Expr::Logical {
            op, left, right, ..
        } => return infix(left, op.as_str(), right, out, depth),
        Expr::Unary { op, argument, .. } => {
            out.push('(');
            out.push_str(op.as_str());
            if op.as_str().ends_with(|c: char| c.is_ascii_alphabetic()) {
                out.push(' ');
            }
            if !print(argument, out, depth + 1) {
                return false;
            }
            out.push(')');
        }
        Expr::Conditional { .. } => {
            out.push_str(INTERMEDIATE);
            out.push_str(INTERMEDIATE);
            out.push_str(INTERMEDIATE);
        }
        _ => out.push_str(INTERMEDIATE),
    }
    true
}

/// `(left op right)`.
fn infix(left: &Expr, op: &str, right: &Expr, out: &mut String, depth: usize) -> bool {
    out.push('(');
    if !print(left, out, depth + 1) {
        return false;
    }
    out.push(' ');
    out.push_str(op);
    out.push(' ');
    if !print(right, out, depth + 1) {
        return false;
    }
    out.push(')');
    true
}

/// `a op b` for an arithmetic operator.
fn fold(op: &str, a: f64, b: f64) -> Option<f64> {
    Some(match op {
        "+" => a + b,
        "-" => a - b,
        "*" => a * b,
        "/" => a / b,
        _ => return None,
    })
}

/// The innermost hint of one of `kinds` around op `pc`.
fn innermost<'a>(hints: &'a [MsgHint], pc: u32, kinds: &[HintKind]) -> Option<&'a MsgHint> {
    hints
        .iter()
        .filter(|h| kinds.contains(&h.kind) && h.start <= pc && pc < h.end)
        .max_by_key(|h| (h.start, core::cmp::Reverse(h.end)))
}

/// The text of the script call that reached a built-in forwarding a call
/// (`Function.prototype.call` / `apply`, directly or through
/// `Reflect.apply`, which keeps no record), as V8 names it when the callee
/// that built-in was given is no function: `None` when another built-in is
/// on the way (V8 then describes the value).
#[must_use]
pub fn forwarded_call_text(realm: &Realm) -> Option<String> {
    use crate::realm::FrameRec;
    let frames = &realm.vm_frames;
    let mut site = realm.vm_site;
    let mut i = frames.len();
    while i > 0 {
        i -= 1;
        let f = &frames[i];
        if f.flags & FrameRec::NATIVE != 0 {
            let name = f
                .callee
                .as_handle()
                .map(Handle::from_raw)
                .and_then(|h| realm.get_property(h, "name"))
                .filter(|v| realm.type_of_value(*v) == "string")
                .map(|v| realm.to_display_string(v));
            if !matches!(
                name.as_deref(),
                Some("call" | "apply" | "bound call" | "bound apply")
            ) {
                return None;
            }
            site = frames.get(i.checked_sub(1)?)?.site;
            continue;
        }
        let (hints, pc) = super::stack_trace::site_hints_at(realm, i, site)?;
        return innermost(&hints, pc, &[HintKind::Call])
            .filter(|h| !h.text.is_empty())
            .map(|h| String::from(&*h.text));
    }
    None
}

/// The plain message of a TDZ check (`Op::CheckTdz`).
pub(crate) const TDZ_MSG: &str = "Cannot access a lexical binding before initialization";

/// The plain suffix of a value-described "not iterable" message.
const NOT_ITERABLE_TAIL: &str = " is not iterable (cannot read property Symbol(Symbol.iterator))";

/// Rewrites the message of the engine-thrown error `err`, raised by the op
/// at site word `site` of the innermost activation, to name the expression
/// a hint there gives (see the module documentation). Leaves any other
/// message as it is.
pub fn fix_message(realm: &mut Realm, err: Handle, site: u64) {
    let Some(msg) = realm
        .plain_own_data(err, "message")
        .and_then(|m| m.as_handle())
        .and_then(|m| realm.string_value(Handle::from_raw(m)))
    else {
        return;
    };
    // (Only a message in a plain form a hint rewrites is worth resolving
    // the site for: that walks a compiled body's pc maps.)
    let candidate = msg.ends_with("is not a function")
        || msg.ends_with("not a constructor")
        || msg.ends_with(NOT_ITERABLE_TAIL)
        || msg == "Cannot read properties of undefined"
        || msg == "Cannot read properties of null"
        || msg == TDZ_MSG;
    if !candidate {
        return;
    }
    let Some((hints, pc)) = super::stack_trace::site_hints(realm, site) else {
        return;
    };
    if hints.is_empty() {
        return;
    }
    let named = |h: &MsgHint, what: &str| {
        msg == what
            || (!h.key.is_empty()
                && msg
                    .strip_suffix(what)
                    .is_some_and(|k| k == alloc::format!("{} ", h.key)))
    };
    let fixed = if let Some(h) =
        innermost(&hints, pc, &[HintKind::Call]).filter(|h| named(h, "is not a function"))
    {
        Some(alloc::format!("{} is not a function", h.text))
    } else if let Some(h) = innermost(&hints, pc, &[HintKind::Construct])
        .filter(|h| named(h, "is not a constructor") || msg == "not a constructor")
    {
        Some(alloc::format!("{} is not a constructor", h.text))
    } else if msg.ends_with(NOT_ITERABLE_TAIL) {
        let kinds = [
            HintKind::Iterate,
            HintKind::IterateCall,
            HintKind::SpreadArg,
        ];
        innermost(&hints, pc, &kinds).map(|h| {
            if h.kind == HintKind::SpreadArg {
                match msg.strip_suffix(NOT_ITERABLE_TAIL) {
                    Some("undefined") => alloc::format!(
                        "{} is not iterable (cannot read property undefined)",
                        h.text
                    ),
                    Some("object null") => {
                        alloc::format!("{} is not iterable (cannot read property null)", h.text)
                    }
                    _ => String::from(
                        "Spread syntax requires ...iterable[Symbol.iterator] to be a function",
                    ),
                }
            } else if h.kind == HintKind::IterateCall {
                alloc::format!(
                    "{} is not a function or its return value is not iterable",
                    h.text
                )
            } else {
                alloc::format!("{} is not iterable", h.text)
            }
        })
    } else if let Some(what) = msg.strip_prefix("Cannot read properties of ")
        && matches!(what, "undefined" | "null")
        && let Some(h) = innermost(&hints, pc, &[HintKind::Destructure])
    {
        let text: &str = if h.text.is_empty() {
            if what == "null" {
                "object null"
            } else {
                "undefined"
            }
        } else {
            &h.text
        };
        Some(if h.key.is_empty() {
            alloc::format!("Cannot destructure '{text}' as it is {what}.")
        } else {
            alloc::format!(
                "Cannot destructure property '{}' of '{text}' as it is {what}.",
                h.key
            )
        })
    } else if msg == TDZ_MSG
        && let Some(h) = innermost(&hints, pc, &[HintKind::Tdz])
    {
        Some(if &*h.text == "this" {
            String::from(
                "Must call super constructor in derived class before accessing 'this' or \
                 returning from derived constructor",
            )
        } else {
            alloc::format!("Cannot access '{}' before initialization", h.text)
        })
    } else {
        None
    };
    if let Some(m) = fixed {
        let s = realm.new_string(&m);
        realm.set_property(err, "message", NanBox::handle(s.to_raw()));
    }
}

/// Renumbers hints after ops were deleted (see `srcpos::Positions::remap`).
pub(crate) fn remap(hints: &mut Hints, map: &[usize]) {
    if hints.is_empty() {
        return;
    }
    let to = |pc: u32| -> u32 {
        map.get(pc as usize)
            .or(map.last())
            .map_or(pc, |&n| u32::try_from(n).unwrap_or(u32::MAX))
    };
    let out: alloc::vec::Vec<MsgHint> = hints
        .iter()
        .map(|h| {
            let mut h = h.clone();
            h.start = to(h.start);
            h.end = to(h.end).max(h.start);
            h
        })
        .collect();
    *hints = out.into();
}

/// Appends the codec record of `hints` to `out` (see `crate::bytecode`):
/// the count, then per hint its start, end, kind, text and key.
pub(crate) fn encode(hints: &[MsgHint], out: &mut alloc::vec::Vec<u8>) {
    put_u32(u32::try_from(hints.len()).unwrap_or(0), out);
    for h in hints {
        put_u32(h.start, out);
        put_u32(h.end, out);
        out.push(h.kind as u8);
        put_str(&h.text, out);
        put_str(&h.key, out);
    }
}

/// Reads what [`encode`] wrote (`None`: malformed).
pub(crate) fn decode(bytes: &[u8]) -> Option<Hints> {
    let mut at = 0;
    let n = get_u32(bytes, &mut at)?;
    let mut out = alloc::vec::Vec::with_capacity((n as usize).min(bytes.len()));
    for _ in 0..n {
        let start = get_u32(bytes, &mut at)?;
        let end = get_u32(bytes, &mut at)?;
        let kind = HintKind::from_u8(*bytes.get(at)?)?;
        at += 1;
        let text = get_str(bytes, &mut at)?;
        let key = get_str(bytes, &mut at)?;
        out.push(MsgHint {
            start,
            end,
            kind,
            text,
            key,
        });
    }
    (at == bytes.len()).then(|| out.into())
}

fn put_u32(v: u32, out: &mut alloc::vec::Vec<u8>) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn put_str(s: &str, out: &mut alloc::vec::Vec<u8>) {
    put_u32(u32::try_from(s.len()).unwrap_or(0), out);
    out.extend_from_slice(s.as_bytes());
}

fn get_u32(bytes: &[u8], at: &mut usize) -> Option<u32> {
    let b = bytes.get(*at..*at + 4)?;
    *at += 4;
    Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

fn get_str(bytes: &[u8], at: &mut usize) -> Option<Box<str>> {
    let n = get_u32(bytes, at)? as usize;
    let b = bytes.get(*at..at.checked_add(n)?)?;
    *at += n;
    Some(core::str::from_utf8(b).ok()?.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_of(src: &str) -> String {
        let prog = crate::parser::Parser::parse_program(src).expect("parses");
        let crate::ast::Stmt::Expr { expression, .. } = &prog.body[0] else {
            panic!("an expression statement");
        };
        String::from(&*expr_text(expression).expect("text"))
    }

    #[test]
    fn renders_as_v8_names_callees() {
        for (src, want) in [
            ("o.a.nope", "o.a.nope"),
            ("o['nope']", "o.nope"),
            ("o[k]", "o[k]"),
            ("o.arr[0]", "o.arr[0]"),
            ("fn()", "fn(...)"),
            ("(0, o.nope)", "(0 , o.nope)"),
            ("[].nope", "[].nope"),
            ("[1, 2].q", "[1,2].q"),
            ("({}).q", "{}.q"),
            ("({a: 1}).q", "{(intermediate value)}.q"),
            ("(function () {}).q", "(intermediate value).q"),
            ("o[k + 'x']", "o[(k + \"x\")]"),
            ("o[1 + 1]", "o[2]"),
            ("(o.a || o.b)", "(o.a || o.b)"),
            ("(typeof o)", "(typeof o)"),
            ("(-o)", "(-o)"),
            ("'s'.q", "\"s\".q"),
            ("this.q", "this.q"),
            ("o?.a.nope", "o?.a.nope"),
        ] {
            assert_eq!(text_of(src), want, "{src}");
        }
    }

    #[test]
    fn hints_round_trip() {
        let hints: Hints = alloc::vec![MsgHint {
            start: 3,
            end: 9,
            kind: HintKind::Destructure,
            text: "o.b".into(),
            key: "a".into(),
        }]
        .into();
        let mut bytes = alloc::vec::Vec::new();
        encode(&hints, &mut bytes);
        assert_eq!(decode(&bytes).as_deref(), Some(&*hints));
        assert!(decode(&bytes[..bytes.len() - 1]).is_none());
    }
}
