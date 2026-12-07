//! The native fast path of `util.inspect` (`js/inspect.js`'s `nat.fast`):
//! formats a tree of plain objects, plain arrays and primitives straight
//! from the heap, with the layout rules of `formatValue` / `formatRaw` /
//! `reduceToSingleString` / `groupArrayElements` (Node 22's output, checked
//! against the same recorded fixtures).
//!
//! It takes only what it can format with no user code and no observable
//! step: an ordinary object whose own properties are exactly its layout's
//! enumerable data keys and whose prototype is the intrinsic
//! `Object.prototype`, or an array with no hole (below what is shown), no
//! named property and the intrinsic `Array.prototype`, while those
//! prototypes keep their `constructor` and carry no `Symbol.toStringTag`
//! or custom inspector (and `Array.prototype` its `Symbol.iterator`);
//! their values are primitives or such objects again. For anything else
//! (a Map, a class instance, a symbol, a cycle, ...) it gives up before
//! producing anything, and the JS formatter takes the value (calling back
//! here for each child). The values a failed attempt passed through are
//! remembered for the rest of that `inspect` call, so a large tree with
//! one exotic leaf is not tried again level by level.

use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;

use crate::heap::Handle;
use crate::nanbox::{NanBox, Unpacked};
use crate::nbexec::{Ctx, Interp};
use crate::shape::Shape;

/// The layouts whose key plans are remembered.
const PLAN_CAP: usize = 32;

/// A layout's key slots and printed `name: ` prefixes.
type Keys = (Rc<[u32]>, Rc<[String]>);

/// How the objects of one layout print: each key's slot and its printed
/// `name: ` prefix; `None` when the layout is not one the fast path takes.
struct KeyPlan {
    shape: Rc<Shape>,
    keys: Option<Keys>,
}

/// The fast path's state, kept across calls (the closure's own).
#[derive(Default)]
pub(crate) struct FastState {
    plans: Vec<KeyPlan>,
    /// The `ctx` the failures below were met under.
    failed_ctx: u64,
    /// Objects an attempt under `failed_ctx` gave up inside.
    failed: Vec<u64>,
    /// The intrinsics and keys [`make_env`] checks, found once.
    intrinsics: Option<Intrinsics>,
}

/// `Object.prototype`, `Array.prototype`, `Object` and `Array` (as
/// persistent slots, which a moving collection updates), the storage keys
/// of `Symbol.toStringTag` and `Symbol.iterator`, and the custom inspector
/// symbol with its key.
struct Intrinsics {
    slots: [u32; 4],
    tag: String,
    iter: String,
    custom: Option<(NanBox, String)>,
}

/// The `ctx` options the layout depends on.
struct Opts {
    /// `None` for `depth: null`.
    depth: Option<f64>,
    break_length: f64,
    max_array: f64,
    max_string: f64,
    /// `None` when `compact` is not a number (`false`).
    compact: Option<f64>,
}

/// The intrinsic prototypes and whether objects over them qualify.
struct Env {
    obj_proto: Handle,
    arr_proto: Handle,
    obj_ok: bool,
    arr_ok: bool,
}

/// The native `nat.fast(ctx, value, recurseTimes, customSymbol)`: the text
/// `formatValue(ctx, value, recurseTimes)` gives, or `undefined` when the
/// value is not one this path takes (then nothing was changed).
pub(crate) fn fast(cx: &mut Ctx<'_>, st: &mut FastState, args: &[NanBox]) -> NanBox {
    let arg = |i: usize| args.get(i).copied().unwrap_or_else(NanBox::undefined);
    let (ctx, value, recurse, custom) = (arg(0), arg(1), arg(2), arg(3));
    let (Some(ctx_raw), Some(value_raw)) = (ctx.as_handle(), value.as_handle()) else {
        return NanBox::undefined();
    };
    let Some(recurse) = recurse.as_number() else {
        return NanBox::undefined();
    };
    if st.failed_ctx == ctx_raw && st.failed.contains(&value_raw) {
        return NanBox::undefined();
    }
    let interp = cx.interp_mut();
    let ctx_h = Handle::from_raw(ctx_raw);
    let value_h = Handle::from_raw(value_raw);
    if !interp.realm().is_object_cell(value_h) && interp.realm().json_plain_array(value_h).is_none()
    {
        return NanBox::undefined();
    }
    let Some((opts, indent, seen, custom_on)) = read_ctx(interp, ctx_h) else {
        return NanBox::undefined();
    };
    let Some(env) = make_env(interp, &mut st.intrinsics, custom_on.then_some(custom)) else {
        return NanBox::undefined();
    };
    if st.failed_ctx != ctx_raw {
        st.failed_ctx = ctx_raw;
        st.failed.clear();
    }
    let mut f = Fmt {
        interp,
        env,
        opts,
        plans: &mut st.plans,
        failed: &mut st.failed,
        stack: seen,
        current_depth: None,
    };
    let Some(out) = f.object(value_h, recurse, indent) else {
        return NanBox::undefined();
    };
    if let Some(d) = f.current_depth {
        f.interp
            .realm_mut()
            .set_property(ctx_h, "currentDepth", NanBox::number(d));
    }
    cx.string(&out)
}

/// The options, `indentationLvl`, the `seen` handles and whether custom
/// inspectors are on, from `ctx`; `None` when one is not of a kind the
/// fast path reproduces.
fn read_ctx(interp: &Interp, ctx: Handle) -> Option<(Opts, usize, Vec<u64>, bool)> {
    let realm = interp.realm();
    let num = |k: &str| realm.get_property(ctx, k).and_then(NanBox::as_number);
    let depth = match realm.get_property(ctx, "depth")?.unpack() {
        Unpacked::Null => None,
        Unpacked::Number(n) => Some(n),
        _ => return None,
    };
    let whole = |n: f64| n.is_infinite() || n.fract() == 0.0;
    let max_array = num("maxArrayLength").filter(|&n| whole(n))?;
    let max_string = num("maxStringLength").filter(|&n| whole(n) && n >= 0.0)?;
    let break_length = num("breakLength")?;
    let compact = realm.get_property(ctx, "compact")?;
    let compact = match compact.unpack() {
        Unpacked::Number(n) => Some(n),
        Unpacked::Bool(false) => None,
        _ => return None,
    };
    let indent = num("indentationLvl").filter(|&n| n >= 0.0 && n.fract() == 0.0 && n < 1e9)?;
    let seen_h = Handle::from_raw(realm.get_property(ctx, "seen")?.as_handle()?);
    let seen = realm
        .array_elements(seen_h)?
        .iter()
        .filter_map(|v| v.as_handle())
        .collect();
    let custom = realm
        .get_property(ctx, "customInspect")
        .is_some_and(|v| realm.truthy(v));
    Some((
        Opts {
            depth,
            break_length,
            max_array,
            max_string,
            compact,
        },
        indent as usize,
        seen,
        custom,
    ))
}

/// The intrinsic prototypes, and whether plain objects / arrays over them
/// print as the fast path prints them. `custom`: the custom-inspector
/// symbol, when custom inspectors are on.
fn make_env(
    interp: &mut Interp,
    cache: &mut Option<Intrinsics>,
    custom: Option<NanBox>,
) -> Option<Env> {
    if cache.is_none() {
        let tag = interp.well_known_symbol("toStringTag");
        let iter = interp.well_known_symbol("iterator");
        let found = [
            NanBox::handle(interp.intrinsic_proto("Object")?.to_raw()),
            NanBox::handle(interp.intrinsic_proto("Array")?.to_raw()),
            interp.intrinsic_global("Object")?,
            interp.intrinsic_global("Array")?,
        ];
        *cache = Some(Intrinsics {
            slots: found.map(|v| interp.persist(v)),
            tag: interp.member_key(tag),
            iter: interp.member_key(iter),
            custom: None,
        });
    }
    let intr = cache.as_mut()?;
    let custom = match custom {
        Some(c) if c.as_handle().is_some() => {
            if intr.custom.as_ref().is_none_or(|(s, _)| *s != c) {
                intr.custom = Some((c, interp.member_key(c)));
            }
            intr.custom.as_ref().map(|(_, k)| k.as_str())
        }
        Some(_) => return None,
        None => None,
    };
    let [obj_proto, arr_proto, obj_ctor, arr_ctor] = intr
        .slots
        .map(|i| interp.persistent(i).unwrap_or_else(NanBox::undefined));
    let obj_proto = Handle::from_raw(obj_proto.as_handle()?);
    let arr_proto = Handle::from_raw(arr_proto.as_handle()?);
    let (tag, iter) = (&intr.tag, &intr.iter);
    let realm = interp.realm();
    let lacks = |p: Handle| !realm.has_own(p, tag) && custom.is_none_or(|c| !realm.has_own(p, c));
    // (A data property: `Array.prototype` keeps its named ones aside.)
    let ctor_is = |p: Handle, c: NanBox| {
        realm.accessor(p, "constructor").is_none()
            && realm.get_property(p, "constructor") == Some(c)
    };
    let obj_chain = lacks(obj_proto) && realm.object_proto(obj_proto).is_none();
    let obj_ok = obj_chain && ctor_is(obj_proto, obj_ctor) && !realm.has_own(obj_proto, iter);
    let arr_ok = obj_chain
        && realm.object_proto(arr_proto) == Some(obj_proto)
        && lacks(arr_proto)
        && ctor_is(arr_proto, arr_ctor)
        && realm.has_own(arr_proto, iter);
    Some(Env {
        obj_proto,
        arr_proto,
        obj_ok,
        arr_ok,
    })
}

struct Fmt<'a> {
    interp: &'a mut Interp,
    env: Env,
    opts: Opts,
    plans: &'a mut Vec<KeyPlan>,
    failed: &'a mut Vec<u64>,
    /// The objects being formatted (the JS formatter's `seen` first).
    stack: Vec<u64>,
    /// `ctx.currentDepth` as `formatRaw` leaves it (`None`: untouched).
    current_depth: Option<f64>,
}

/// What a value is, for the fast path.
enum Kind {
    Object(Rc<[u32]>, Rc<[String]>),
    Array(usize),
}

impl Fmt<'_> {
    /// `formatValue(ctx, v, recurse)` with `ctx.indentationLvl` at `indent`;
    /// `None` when `v` is not one the fast path takes.
    fn value(&mut self, v: NanBox, recurse: f64, indent: usize) -> Option<String> {
        match v.unpack() {
            Unpacked::Number(n) => return Some(number_text(n)),
            Unpacked::Bool(b) => return Some(String::from(if b { "true" } else { "false" })),
            Unpacked::Undefined => return Some(String::from("undefined")),
            Unpacked::Null => return Some(String::from("null")),
            _ => {}
        }
        let raw = v.as_handle()?;
        let h = Handle::from_raw(raw);
        match self.interp.realm().type_of_value(v) {
            "string" => {
                let bytes = self.interp.realm().string_bytes(h)?;
                self.string(&wtf8_units(&bytes), indent)
            }
            "bigint" => {
                let n = self.interp.realm().bigint_at(h)?;
                let mut s = n.to_str_radix(10);
                s.push('n');
                Some(s)
            }
            "object" => self.object(h, recurse, indent),
            _ => None,
        }
    }

    /// What `h` is, when the fast path takes it.
    fn kind(&mut self, h: Handle) -> Option<Kind> {
        let realm = self.interp.realm();
        if let Some(proto) = realm.json_plain_array(h) {
            if !self.env.arr_ok || proto != Some(self.env.arr_proto) {
                return None;
            }
            return Some(Kind::Array(realm.array_length(h)?));
        }
        let shape = realm.plain_keyed_shape(h)?;
        if !self.env.obj_ok
            || realm.object_proto(h) != Some(self.env.obj_proto)
            || realm.is_function_proto_intrinsic(h)
        {
            return None;
        }
        let at = match self.plans.iter().position(|p| Rc::ptr_eq(&p.shape, shape)) {
            Some(at) => at,
            None => {
                let shape = Rc::clone(shape);
                let keys = self.plan_keys(h, &shape);
                if self.plans.len() >= PLAN_CAP {
                    self.plans.remove(0);
                }
                self.plans.push(KeyPlan { shape, keys });
                self.plans.len() - 1
            }
        };
        let (slots, names) = self.plans[at].keys.as_ref()?;
        if self.interp.is_mapped_arguments(h) {
            return None;
        }
        Some(Kind::Object(Rc::clone(slots), Rc::clone(names)))
    }

    /// The slots and printed names of `h`'s keys (of layout `shape`), or
    /// `None` when a key is internal, escaped, or `constructor` (which
    /// changes the printed class name).
    fn plan_keys(&self, h: Handle, shape: &Rc<Shape>) -> Option<Keys> {
        if shape
            .keys()
            .iter()
            .any(|k| crate::realm::is_internal_key(k))
        {
            return None;
        }
        let names = self.interp.realm().object_keys(h)?;
        if names
            .iter()
            .any(|k| k.starts_with('\0') || k == "constructor")
        {
            return None;
        }
        let slots: Rc<[u32]> = names
            .iter()
            .map(|k| shape.lookup(k))
            .collect::<Option<_>>()?;
        let printed: Rc<[String]> = names.iter().map(|k| key_name(k)).collect();
        Some((slots, printed))
    }

    /// `formatValue` of the object at `h` (see [`kind`](Self::kind)).
    fn object(&mut self, h: Handle, recurse: f64, indent: usize) -> Option<String> {
        let raw = h.to_raw();
        if self.stack.contains(&raw) || self.failed.contains(&raw) || crate::stack::exhausted() {
            return None;
        }
        let kind = self.kind(h)?;
        let r = self.object_of(h, kind, recurse, indent);
        if r.is_none() {
            self.failed.push(raw);
        }
        r
    }

    fn object_of(&mut self, h: Handle, kind: Kind, recurse: f64, indent: usize) -> Option<String> {
        let depth_cut = self.opts.depth.is_some_and(|d| recurse > d);
        match kind {
            Kind::Object(slots, names) => {
                if slots.is_empty() {
                    return Some(String::from("{}"));
                }
                if depth_cut {
                    return Some(String::from("[Object]"));
                }
                let shape = Rc::clone(self.interp.realm().plain_keyed_shape(h)?);
                let mut vals = alloc::vec![NanBox::undefined(); slots.len()];
                if !self
                    .interp
                    .realm()
                    .json_slots_under(h, &shape, &slots, &mut vals)
                {
                    return None;
                }
                let rt = recurse + 1.0;
                self.current_depth = Some(rt);
                self.stack.push(h.to_raw());
                let mut output = Vec::with_capacity(vals.len());
                for (v, name) in vals.into_iter().zip(names.iter()) {
                    let s = self.value(v, rt, indent + 2)?;
                    let mut e = String::with_capacity(name.len() + s.len());
                    e.push_str(name);
                    e.push_str(&s);
                    output.push(e);
                }
                self.stack.pop();
                Some(self.reduce(output, "{", "}", None, rt, indent))
            }
            Kind::Array(len) => {
                if len == 0 {
                    return Some(String::from("[]"));
                }
                if depth_cut {
                    return Some(String::from("[Array]"));
                }
                let max = self.opts.max_array.max(0.0).min(len as f64) as usize;
                // The shown elements, and the one after them that
                // `groupArrayElements` looks at, are all present.
                let elems: Vec<NanBox> = {
                    let e = self.interp.realm().array_elements(h)?;
                    let look = (max + 1).min(len);
                    if e.len() < look || e[..look].iter().any(|v| v.is_hole()) {
                        return None;
                    }
                    e[..look].to_vec()
                };
                let rt = recurse + 1.0;
                self.current_depth = Some(rt);
                self.stack.push(h.to_raw());
                let mut output = Vec::with_capacity(max + 1);
                for &v in &elems[..max] {
                    output.push(self.value(v, rt, indent + 2)?);
                }
                self.stack.pop();
                if len > max {
                    let n = len - max;
                    output.push(alloc::format!(
                        "... {n} more item{}",
                        if n > 1 { "s" } else { "" }
                    ));
                }
                Some(self.reduce(output, "[", "]", Some(&elems), rt, indent))
            }
        }
    }

    /// `formatPrimitive` of a string (as UTF-16 code units).
    fn string(&self, units: &[u16], indent: usize) -> Option<String> {
        let mut value = units;
        let mut trailer = String::new();
        if (value.len() as f64) > self.opts.max_string {
            let keep = self.opts.max_string as usize;
            let more = value.len() - keep;
            value = &value[..keep];
            trailer = alloc::format!(
                "... {more} more character{}",
                if more > 1 { "s" } else { "" }
            );
        }
        let len = value.len() as f64;
        if value.len() > 16 && len > self.opts.break_length - indent as f64 - 4.0 {
            let mut out = String::new();
            let sep = {
                let mut s = String::from(" +\n");
                push_spaces(&mut s, indent + 2);
                s
            };
            let mut start = 0;
            let mut first = true;
            loop {
                let nl = value[start..]
                    .iter()
                    .position(|&c| c == 10)
                    .map(|p| p + start);
                let end = match nl {
                    Some(nl) if nl != value.len() - 1 => nl + 1,
                    _ => value.len(),
                };
                if !first {
                    out.push_str(&sep);
                }
                first = false;
                out.push_str(&str_escape(&value[start..end]));
                if end == value.len() {
                    break;
                }
                start = end;
            }
            out.push_str(&trailer);
            return Some(out);
        }
        let mut out = str_escape(value);
        out.push_str(&trailer);
        Some(out)
    }

    /// `reduceToSingleString` (no base: the fast path's objects have none);
    /// `elems` are an array's elements (its entries may be grouped).
    fn reduce(
        &self,
        mut output: Vec<String>,
        open: &str,
        close: &str,
        elems: Option<&[NanBox]>,
        rt: f64,
        indent: usize,
    ) -> String {
        if let Some(compact) = self.opts.compact
            && compact >= 1.0
        {
            let entries = output.len();
            if let Some(elems) = elems
                && entries > 6
            {
                output = self.group(output, indent, elems, compact);
            }
            if self.current_depth.unwrap_or(0.0) - rt < compact && entries == output.len() {
                let start = output.len() + indent + open.len() + 10;
                if self.below_break_length(&output, start) {
                    let joined = output.join(", ");
                    if !joined.contains('\n') {
                        let mut s = String::with_capacity(joined.len() + 4);
                        s.push_str(open);
                        s.push(' ');
                        s.push_str(&joined);
                        s.push(' ');
                        s.push_str(close);
                        return s;
                    }
                }
            }
        }
        let mut ind = String::from("\n");
        push_spaces(&mut ind, indent);
        let mut s = String::new();
        s.push_str(open);
        s.push_str(&ind);
        s.push_str("  ");
        let mut sep = String::from(",");
        sep.push_str(&ind);
        sep.push_str("  ");
        s.push_str(&output.join(&sep));
        s.push_str(&ind);
        s.push_str(close);
        s
    }

    /// `isBelowBreakLength` with no base.
    fn below_break_length(&self, output: &[String], start: usize) -> bool {
        let bl = self.opts.break_length;
        let mut total = (output.len() + start) as f64;
        if total + output.len() as f64 > bl {
            return false;
        }
        for o in output {
            total += len16(o) as f64;
            if total > bl {
                return false;
            }
        }
        true
    }

    /// `groupArrayElements`: short entries laid out in aligned columns.
    fn group(
        &self,
        output: Vec<String>,
        indent: usize,
        elems: &[NanBox],
        compact: f64,
    ) -> Vec<String> {
        let mut total = 0.0f64;
        let mut max_len = 0usize;
        let mut out_len = output.len();
        if self.opts.max_array < output.len() as f64 {
            out_len -= 1;
        }
        const SEP: usize = 2;
        let data_len: Vec<usize> = output[..out_len].iter().map(|o| width(o)).collect();
        for &l in &data_len {
            total += (l + SEP) as f64;
            max_len = max_len.max(l);
        }
        let actual_max = (max_len + SEP) as f64;
        let bl = self.opts.break_length;
        if !(actual_max * 3.0 + (indent as f64) < bl && (total / actual_max > 5.0 || max_len <= 6))
        {
            return output;
        }
        let average_bias = (actual_max - total / output.len() as f64).sqrt();
        let biased_max = (actual_max - 3.0 - average_bias).max(1.0);
        let columns = ((2.5 * biased_max * out_len as f64).sqrt() / biased_max)
            .round()
            .min(((bl - indent as f64) / actual_max).floor())
            .min(compact * 4.0)
            .min(15.0);
        if columns.is_nan() || columns <= 1.0 {
            return output;
        }
        let columns = columns as usize;
        let max_line: Vec<usize> = (0..columns)
            .map(|c| {
                let mut line = 0;
                let mut j = c;
                while j < out_len {
                    line = line.max(data_len[j]);
                    j += columns;
                }
                line + SEP
            })
            .collect();
        let pad_start = (0..output.len()).all(|v| {
            elems.get(v).is_some_and(|&e| {
                e.as_number().is_some() || self.interp.realm().type_of_value(e) == "bigint"
            })
        });
        let mut tmp = Vec::new();
        let mut row = 0;
        while row < out_len {
            let end = (row + columns).min(out_len);
            let mut s = String::new();
            let mut k = row;
            while k + 1 < end {
                let padding = max_line[k - row] + len16(&output[k]) - data_len[k];
                let mut item = output[k].clone();
                item.push_str(", ");
                pad(&mut s, &item, padding, pad_start);
                k += 1;
            }
            if pad_start {
                let last =
                    (max_line[k - row] + len16(&output[k])).saturating_sub(data_len[k] + SEP);
                pad(&mut s, &output[k], last, true);
            } else {
                s.push_str(&output[k]);
            }
            tmp.push(s);
            row += columns;
        }
        if self.opts.max_array < output.len() as f64 {
            tmp.push(output[out_len].clone());
        }
        tmp
    }
}

/// Appends `s` padded with spaces to `n` UTF-16 units, at the start
/// (`padStart`) or the end.
fn pad(out: &mut String, s: &str, n: usize, start: bool) {
    let fill = n.saturating_sub(len16(s));
    if start {
        push_spaces(out, fill);
        out.push_str(s);
    } else {
        out.push_str(s);
        push_spaces(out, fill);
    }
}

fn push_spaces(s: &mut String, n: usize) {
    s.extend(core::iter::repeat_n(' ', n));
}

/// The length of `s` in UTF-16 code units.
fn len16(s: &str) -> usize {
    if s.is_ascii() {
        s.len()
    } else {
        s.chars().map(char::len_utf16).sum()
    }
}

/// `Number::toString`, with `-0` as `-0`.
fn number_text(n: f64) -> String {
    if n == 0.0 && n.is_sign_negative() {
        return String::from("-0");
    }
    let mut buf = [0u8; crate::realm::ryu::NUMBER_TEXT_MAX];
    let len = crate::realm::ryu::write_js_number(n, &mut buf);
    String::from_utf8_lossy(&buf[..len]).into_owned()
}

/// A property key as `formatProperty` prints it, with its `: `.
fn key_name(k: &str) -> String {
    let b = k.as_bytes();
    let ident = b
        .first()
        .is_some_and(|c| c.is_ascii_alphabetic() || *c == b'_')
        && b.iter().all(|c| c.is_ascii_alphanumeric() || *c == b'_');
    let mut s = if k == "__proto__" {
        String::from("['__proto__']")
    } else if ident {
        String::from(k)
    } else {
        str_escape(&k.encode_utf16().collect::<Vec<u16>>())
    };
    s.push_str(": ");
    s
}

/// WTF-8 bytes as UTF-16 code units (lone surrogates kept).
fn wtf8_units(b: &[u8]) -> Vec<u16> {
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        let (cp, n) = if c < 0x80 {
            (u32::from(c), 1)
        } else if c < 0xE0 && i + 1 < b.len() {
            ((u32::from(c & 0x1F) << 6) | u32::from(b[i + 1] & 0x3F), 2)
        } else if c < 0xF0 && i + 2 < b.len() {
            (
                (u32::from(c & 0x0F) << 12)
                    | (u32::from(b[i + 1] & 0x3F) << 6)
                    | u32::from(b[i + 2] & 0x3F),
                3,
            )
        } else if i + 3 < b.len() {
            (
                (u32::from(c & 0x07) << 18)
                    | (u32::from(b[i + 1] & 0x3F) << 12)
                    | (u32::from(b[i + 2] & 0x3F) << 6)
                    | u32::from(b[i + 3] & 0x3F),
                4,
            )
        } else {
            (0xFFFD, 1)
        };
        if cp >= 0x1_0000 {
            let v = cp - 0x1_0000;
            out.push(0xD800 | (v >> 10) as u16);
            out.push(0xDC00 | (v & 0x3FF) as u16);
        } else {
            out.push(cp as u16);
        }
        i += n;
    }
    out
}

/// `strEscape`: the string quoted the way Node picks quotes, with control
/// characters, the quote (when single), backslashes and lone surrogates
/// escaped.
fn str_escape(units: &[u16]) -> String {
    let has = |c: u16| units.contains(&c);
    let mut quote = b'\'';
    if has(39) {
        if !has(34) {
            quote = b'"';
        } else if !has(96) && !units.windows(2).any(|w| w == [36, 123]) {
            quote = b'`';
        }
    }
    let mut out = String::with_capacity(units.len() + 2);
    out.push(char::from(quote));
    let mut i = 0;
    while i < units.len() {
        let c = units[i];
        if (c == 39 && quote == b'\'') || c == 92 || c < 32 || (c > 126 && c < 160) {
            push_meta(&mut out, c);
        } else if (0xD800..=0xDFFF).contains(&c) {
            let pair = c <= 0xDBFF
                && units
                    .get(i + 1)
                    .is_some_and(|d| (0xDC00..=0xDFFF).contains(d));
            if pair {
                let cp =
                    0x1_0000 + ((u32::from(c) - 0xD800) << 10) + (u32::from(units[i + 1]) - 0xDC00);
                out.push(char::from_u32(cp).unwrap_or('\u{FFFD}'));
                i += 1;
            } else {
                out.push_str(&alloc::format!("\\u{c:x}"));
            }
        } else {
            out.push(char::from_u32(u32::from(c)).unwrap_or('\u{FFFD}'));
        }
        i += 1;
    }
    out.push(char::from(quote));
    out
}

/// The escape `strEscape` prints for the code unit `c`.
fn push_meta(out: &mut String, c: u16) {
    match c {
        8 => out.push_str("\\b"),
        9 => out.push_str("\\t"),
        10 => out.push_str("\\n"),
        12 => out.push_str("\\f"),
        13 => out.push_str("\\r"),
        39 => out.push_str("\\'"),
        92 => out.push_str("\\\\"),
        _ => out.push_str(&alloc::format!("\\x{c:02X}")),
    }
}

/// `getStringWidth(str, false)`: terminal cells (wide East Asian
/// characters and most emoji two, combining marks and zero-width ones
/// none).
fn width(s: &str) -> usize {
    if s.bytes().all(|b| (0x20..0x7f).contains(&b)) {
        return s.len();
    }
    let mut w = 0;
    for ch in s.chars() {
        let cp = u32::from(ch);
        if cp < 0x7f && cp > 0x1f {
            w += 1;
        } else if !is_zero_width(cp) {
            w += if is_wide(cp) { 2 } else { 1 };
        }
    }
    w
}

fn is_wide(cp: u32) -> bool {
    (0x1100..=0x115f).contains(&cp)
        || cp == 0x2329
        || cp == 0x232a
        || ((0x2e80..=0x3247).contains(&cp) && cp != 0x303f)
        || (0x3250..=0x4dbf).contains(&cp)
        || (0x4e00..=0xa4c6).contains(&cp)
        || (0xa960..=0xa97c).contains(&cp)
        || (0xac00..=0xd7a3).contains(&cp)
        || (0xf900..=0xfaff).contains(&cp)
        || (0xfe10..=0xfe19).contains(&cp)
        || (0xfe30..=0xfe6b).contains(&cp)
        || (0xff01..=0xff60).contains(&cp)
        || (0xffe0..=0xffe6).contains(&cp)
        || (0x1b000..=0x1b001).contains(&cp)
        || (0x1f200..=0x1f251).contains(&cp)
        || (0x1f300..=0x1f64f).contains(&cp)
        || (0x1f900..=0x1f9ff).contains(&cp)
        || (0x20000..=0x3fffd).contains(&cp)
}

fn is_zero_width(cp: u32) -> bool {
    cp <= 0x1f
        || (0x7f..=0x9f).contains(&cp)
        || (0x300..=0x36f).contains(&cp)
        || (0x200b..=0x200f).contains(&cp)
        || (0x20d0..=0x20ff).contains(&cp)
        || (0xfe00..=0xfe0f).contains(&cp)
        || (0xfe20..=0xfe2f).contains(&cp)
        || (0xe0100..=0xe01ef).contains(&cp)
}
