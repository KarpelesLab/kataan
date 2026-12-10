//! `util.inspect` / `util.format` / `util.formatWithOptions` and the
//! formatting behind `console.log` (ROADMAP §4.3 / §4.5).
//!
//! The formatter is a JavaScript prelude (`js/inspect.js`, an original
//! implementation of Node 22's output, checked byte for byte against
//! Node-recorded fixtures in `testdata/node/inspect/`). It is evaluated on
//! first use — the first `console.log` of anything but primitives, or the
//! first read of `util.inspect` / `util.format` / ... — so a program that
//! never needs it pays nothing; its exports are kept in a hidden slot of the
//! global object. A handful of native probes give it what JS cannot see
//! (an object's internal-slot kind, a proxy's target, a promise's state, a
//! wrapper's primitive, a live Map / Set iterator's remaining items), and
//! `nat.fast` (`inspect_fast.rs`) formats plain objects, arrays and
//! primitives natively.
//!
//! `format_log` has a native fast path for the common `console.log` of
//! strings, numbers, booleans, `undefined` and `null`, which never loads
//! the prelude.

use alloc::string::{String, ToString};
use alloc::vec::Vec;

use super::support::run_prelude_unrooted;
use crate::heap::Handle;
use crate::nanbox::NanBox;
use crate::nbexec::{Ctx, Interp};

/// The hidden global slot holding the prelude's exports once loaded.
const API_SLOT: &str = "\u{0}inspectApi";

/// The prelude's exports (`{ inspect, format, formatWithOptions,
/// formatWithOptionsInternal, stripVTControlCharacters, table, ... }`),
/// evaluating it on the first call.
///
/// # Errors
/// A value thrown while building the native probes (never in practice).
pub(crate) fn api(cx: &mut Ctx<'_>) -> Result<NanBox, NanBox> {
    let g = cx.global();
    let gh = Handle::from_raw(g.as_handle().unwrap_or(0));
    if let Some(v) = cx.interp_mut().realm().get_property(gh, API_SLOT) {
        return Ok(v);
    }
    let nat = probes(cx.interp_mut());
    // (Loaded on first use from wherever a value is inspected — `console.log`
    // and `util.inspect`, whose callers hold their arguments: never collects
    // as a nested run. Called from no host call at all — Rust inspecting a
    // value outside any run — it is the outermost run, which does collect:
    // `nat` is rooted for it.)
    let factory = cx.holding(&[nat], |cx| {
        run_prelude_unrooted(
            cx.interp_mut(),
            "util/inspect",
            include_str!("js/inspect.js"),
        )
    });
    let api = cx.call(factory, NanBox::undefined(), &[nat])?;
    cx.interp_mut()
        .realm_mut()
        .set_hidden_property(gh, API_SLOT, api);
    Ok(api)
}

/// The `nat` object of native probes `js/inspect.js` is built over.
fn probes(interp: &mut Interp) -> NanBox {
    let nat = interp.realm_mut().new_object();
    let kind = interp.register_fn("kind", 1, |cx, _this, args| {
        let v = args.first().copied().unwrap_or_else(NanBox::undefined);
        match cx.interp_mut().inspect_kind(v) {
            Some(k) => Ok(cx.string(k)),
            None => Ok(NanBox::undefined()),
        }
    });
    interp.realm_mut().set_property(nat, "kind", kind);
    // (The native class an error was made by: `URIError`.)
    let error_class = interp.register_fn("errorClass", 1, |cx, _this, args| {
        let v = args.first().copied().unwrap_or_else(NanBox::undefined);
        match cx.interp_mut().error_class_name(v) {
            Some(k) => Ok(cx.string(k)),
            None => Ok(NanBox::undefined()),
        }
    });
    interp
        .realm_mut()
        .set_property(nat, "errorClass", error_class);
    // (Whether a value is a `DOMException`, its prototype gone or not: V8
    // still names it by its class — 'DOMException', 'Object' for one a
    // subclass made, '' for none.)
    let dom_exception = interp.register_fn("domException", 1, |cx, _this, args| {
        let v = args.first().copied().unwrap_or_else(NanBox::undefined);
        let brand = cx.interp_mut().global_object().and_then(|g| {
            cx.interp_mut()
                .realm()
                .get_property(g, super::support::DOM_BRAND_SLOT)
        });
        let Some(brand) = brand else {
            return Ok(cx.string(""));
        };
        cx.call(brand, NanBox::undefined(), &[v])
    });
    interp
        .realm_mut()
        .set_property(nat, "domException", dom_exception);
    let proxy = interp.register_fn("proxy", 1, |cx, _this, args| {
        let v = args.first().copied().unwrap_or_else(NanBox::undefined);
        let Some(h) = v.as_handle().map(Handle::from_raw) else {
            return Ok(NanBox::undefined());
        };
        let realm = cx.interp_mut().realm();
        let Some((target, handler)) = realm.proxy_at(h) else {
            return Ok(NanBox::undefined());
        };
        if realm.proxy_revoked(h) {
            return Ok(NanBox::null());
        }
        let pair = alloc::vec![
            NanBox::handle(target.to_raw()),
            NanBox::handle(handler.to_raw())
        ];
        Ok(cx.new_array(pair))
    });
    interp.realm_mut().set_property(nat, "proxy", proxy);
    let promise = interp.register_fn("promise", 1, |cx, _this, args| {
        let v = args.first().copied().unwrap_or_else(NanBox::undefined);
        let pair = match cx.interp_mut().promise_result(v) {
            None => alloc::vec![NanBox::number(0.0), NanBox::undefined()],
            Some((true, r)) => alloc::vec![NanBox::number(1.0), r],
            Some((false, r)) => alloc::vec![NanBox::number(2.0), r],
        };
        Ok(cx.new_array(pair))
    });
    interp.realm_mut().set_property(nat, "promise", promise);
    let boxed = interp.register_fn("boxed", 1, |cx, _this, args| {
        let v = args.first().copied().unwrap_or_else(NanBox::undefined);
        Ok(cx
            .interp_mut()
            .inspect_boxed(v)
            .unwrap_or_else(NanBox::undefined))
    });
    interp.realm_mut().set_property(nat, "boxed", boxed);
    let preview = interp.register_fn("iteratorPreview", 1, |cx, _this, args| {
        let v = args.first().copied().unwrap_or_else(NanBox::undefined);
        match cx.interp_mut().inspect_iterator_preview(v) {
            Some((items, pairs)) => {
                let list = cx.new_array(items);
                Ok(cx.new_array(alloc::vec![list, NanBox::boolean(pairs)]))
            }
            None => Ok(NanBox::undefined()),
        }
    });
    interp
        .realm_mut()
        .set_property(nat, "iteratorPreview", preview);
    // (Whether a function is one V8 gives own `arguments` / `caller`: an
    // ordinary, source-declared, sloppy-mode one.)
    let legacy = interp.register_fn("legacyFn", 1, |cx, _this, args| {
        let v = args.first().copied().unwrap_or_else(NanBox::undefined);
        let interp = cx.interp_mut();
        let yes = v.as_handle().map(Handle::from_raw).is_some_and(|h| {
            interp.realm().type_of_value(v) == "function" && interp.inspect_sloppy_fn(h)
        });
        Ok(NanBox::boolean(yes))
    });
    interp.realm_mut().set_property(nat, "legacyFn", legacy);
    // (A WeakMap's live entries as `[k1, v1, k2, v2, ...]`, a WeakSet's as
    // `[v1, v2, ...]`.)
    let weak = interp.register_fn("weakEntries", 1, |cx, _this, args| {
        let v = args.first().copied().unwrap_or_else(NanBox::undefined);
        let realm = cx.interp_mut().realm();
        let mut items = Vec::new();
        if let Some(h) = v.as_handle().map(Handle::from_raw)
            && realm.collection_is_weak(h)
            && let (Some(set), Some(entries)) =
                (realm.collection_is_set(h), realm.collection_entries(h))
        {
            for (k, val) in entries {
                items.push(k);
                if !set {
                    items.push(val);
                }
            }
        }
        Ok(cx.new_array(items))
    });
    interp.realm_mut().set_property(nat, "weakEntries", weak);
    let mut state = super::inspect_fast::FastState::default();
    let fast = interp.register_fn("fast", 4, move |cx, _this, args| {
        Ok(super::inspect_fast::fast(cx, &mut state, args))
    });
    interp.realm_mut().set_property(nat, "fast", fast);
    // (The built-in `Buffer.prototype.inspect`, which leaves a buffer to the
    // formatter's own `<Buffer ..>`.)
    let buffer_inspect = interp.register_fn("bufferInspect", 0, |cx, _this, _args| {
        Ok(super::buffer::builtin_inspect(cx.interp_mut()).unwrap_or_else(NanBox::undefined))
    });
    interp
        .realm_mut()
        .set_property(nat, "bufferInspect", buffer_inspect);
    let buffer_max = interp.register_fn("bufferMax", 0, |cx, _this, _args| {
        Ok(NanBox::number(super::buffer::inspect_max_bytes(
            cx.interp_mut(),
        )))
    });
    interp
        .realm_mut()
        .set_property(nat, "bufferMax", buffer_max);
    NanBox::handle(nat.to_raw())
}

/// Whether console output to stdout (or stderr, `to_err`) is colored, as
/// Node decides: a terminal (when the host streams its stdio) unless
/// `NO_COLOR` / `NODE_DISABLE_COLORS` is set or `TERM` is `dumb`;
/// `FORCE_COLOR` (other than `0`) forces it.
#[must_use]
pub(crate) fn console_colors(to_err: bool) -> bool {
    #[cfg(feature = "std")]
    {
        if let Ok(f) = std::env::var("FORCE_COLOR") {
            return f != "0" && f != "false";
        }
        if !super::stdio::is_streaming() {
            return false;
        }
        let tty = if to_err {
            use std::io::IsTerminal;
            std::io::stderr().is_terminal()
        } else {
            super::stdio::stdout_is_tty()
        };
        tty && std::env::var_os("NO_COLOR").is_none()
            && std::env::var_os("NODE_DISABLE_COLORS").is_none()
            && std::env::var("TERM").map_or(true, |t| t != "dumb")
    }
    #[cfg(not(feature = "std"))]
    {
        let _ = to_err;
        false
    }
}

/// The inspect options console methods pass (`{ colors: true }` on a color
/// terminal, else `undefined`, i.e. the defaults).
fn console_options(cx: &mut Ctx<'_>, to_err: bool) -> NanBox {
    if console_colors(to_err) {
        let o = cx.new_object();
        cx.set(o, "colors", NanBox::boolean(true));
        o
    } else {
        NanBox::undefined()
    }
}

/// The text `console.log(...args)` prints (Node's `formatWithOptions`).
///
/// # Errors
/// What a custom inspector, getter or `toString` throws.
pub(crate) fn format_log(
    cx: &mut Ctx<'_>,
    args: &[NanBox],
    to_err: bool,
) -> Result<String, NanBox> {
    if let Some(s) = format_fast(cx, args) {
        return Ok(s);
    }
    let api = api(cx)?;
    let f = cx.get(api, "formatWithOptionsInternal")?;
    let opts = console_options(cx, to_err);
    let list = cx.new_array(args.to_vec());
    let r = cx.call(f, NanBox::undefined(), &[opts, list])?;
    cx.to_string(r)
}

/// `inspect(v, options)` with the console's options and `extra` merged in
/// (`console.dir`).
///
/// # Errors
/// What a custom inspector or getter throws.
pub(crate) fn inspect_for_dir(
    cx: &mut Ctx<'_>,
    v: NanBox,
    extra: NanBox,
) -> Result<String, NanBox> {
    let api = api(cx)?;
    let inspect = cx.get(api, "inspect")?;
    let o = cx.new_object();
    cx.set(o, "customInspect", NanBox::boolean(false));
    if console_colors(false) {
        cx.set(o, "colors", NanBox::boolean(true));
    }
    if cx.is_object(extra) {
        for k in cx.own_keys(extra) {
            let val = cx.get(extra, &k)?;
            cx.set(o, &k, val);
        }
    }
    let r = cx.call(inspect, NanBox::undefined(), &[v, o])?;
    cx.to_string(r)
}

/// `console.table(data, properties)`'s text, or `None` when `data` is not
/// tabular (Node then logs it).
///
/// # Errors
/// What inspecting a cell throws.
pub(crate) fn table(
    cx: &mut Ctx<'_>,
    data: NanBox,
    props: NanBox,
) -> Result<Option<String>, NanBox> {
    if !cx.is_object(data) {
        return Ok(None);
    }
    let api = api(cx)?;
    let f = cx.get(api, "table")?;
    let opts = console_options(cx, false);
    let r = cx.call(f, NanBox::undefined(), &[data, props, opts])?;
    if r.is_undefined() {
        Ok(None)
    } else {
        cx.to_string(r).map(Some)
    }
}

/// `console.log`'s output for arguments that are all primitives printed
/// as-is (no `%` directive to apply), without the prelude; `None` otherwise.
fn format_fast(cx: &mut Ctx<'_>, args: &[NanBox]) -> Option<String> {
    let mut out = String::new();
    for (i, &a) in args.iter().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        if let Some(n) = a.as_number() {
            if n == 0.0 && n.is_sign_negative() {
                out.push_str("-0");
            } else {
                out.push_str(&cx.to_string(a).ok()?);
            }
            continue;
        }
        match cx.type_of(a) {
            "string" => {
                let s = cx.to_string(a).ok()?;
                if i == 0 && args.len() > 1 && s.contains('%') {
                    return None;
                }
                out.push_str(&s);
            }
            "boolean" => out.push_str(if cx.to_boolean(a) { "true" } else { "false" }),
            "undefined" => out.push_str("undefined"),
            _ if a.is_null() => out.push_str("null"),
            _ => return None,
        }
    }
    Some(out)
}

/// Defines `util.inspect`, `util.format`, `util.formatWithOptions` and
/// `util.stripVTControlCharacters` on `util` as accessors that load the
/// prelude on first read and then become the prelude's own functions (so
/// `util.inspect` is the very function a custom inspector receives).
pub(crate) fn install_util(interp: &mut Interp, util: Handle) {
    let slot = interp.persist(NanBox::handle(util.to_raw()));
    for name in [
        "inspect",
        "format",
        "formatWithOptions",
        "stripVTControlCharacters",
    ] {
        let getter = interp.register_fn(name, 0, move |cx, _this, _args| {
            let api = api(cx)?;
            let f = cx.get(api, name)?;
            let util = cx.persistent(slot);
            cx.delete(util, name);
            cx.set(util, name, f);
            Ok(f)
        });
        let setter = interp.register_fn(name, 1, move |cx, _this, args| {
            let util = cx.persistent(slot);
            let v = args.first().copied().unwrap_or_else(NanBox::undefined);
            cx.delete(util, name);
            cx.set(util, name, v);
            Ok(NanBox::undefined())
        });
        interp
            .realm_mut()
            .define_fresh_accessor(util, name, (getter, setter), true);
    }
}

/// `util.inspect(v)` with the default options, as a Rust string (for host
/// code that prints a value).
///
/// # Errors
/// What a custom inspector or getter throws.
pub fn inspect(cx: &mut Ctx<'_>, v: NanBox) -> Result<String, NanBox> {
    let api = api(cx)?;
    let f = cx.get(api, "inspect")?;
    let r = cx.call(f, NanBox::undefined(), &[v])?;
    cx.to_string(r)
}

/// `Buffer.prototype.inspect`: `buf` as `util.inspect(buf, options)` prints
/// a buffer (`<Buffer 68 69>`).
///
/// # Errors
/// A `TypeError` when `buf` is not a typed array; what a getter throws.
pub(crate) fn inspect_buffer(
    cx: &mut Ctx<'_>,
    buf: NanBox,
    options: NanBox,
) -> Result<NanBox, NanBox> {
    let api = cx.holding(&[buf, options], api)?;
    let f = cx.get(api, "inspectBuffer")?;
    cx.call(f, NanBox::undefined(), &[buf, options])
}

/// `str` with every line after the first indented by `indent` (console
/// groups indent continuation lines too).
#[must_use]
pub(crate) fn indent_lines(s: &str, indent: &str) -> String {
    if indent.is_empty() {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len() + indent.len() * 2);
    out.push_str(indent);
    let parts: Vec<&str> = s.split('\n').collect();
    for (i, p) in parts.iter().enumerate() {
        if i > 0 {
            out.push('\n');
            out.push_str(indent);
        }
        out.push_str(p);
    }
    out
}
