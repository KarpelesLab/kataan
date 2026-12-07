//! The native fast path of `util.inspect` (`js/inspect.js`'s `nat.fast`):
//! formats a tree of objects, arrays, collections, typed arrays and
//! primitives straight from the heap, with the layout rules of
//! `formatValue` / `formatRaw` / `reduceToSingleString` /
//! `groupArrayElements` (Node 22's output, checked against the same
//! recorded fixtures).
//!
//! It takes only what it can format with no user code and no observable
//! step:
//!
//! - an ordinary object (a plain one, a class instance `Foo { a: 1 }`, a
//!   null-prototype one `[Object: null prototype] {}`, one with a
//!   `Symbol.toStringTag` data property on its prototype chain), whose own
//!   enumerable properties are data properties or accessors (`[Getter]`,
//!   `[Setter]`, `[Getter/Setter]` — but not with the `getters` option,
//!   which calls them), symbol keys included;
//! - an array with no named property and the intrinsic `Array.prototype`,
//!   holes included (`<1 empty item>`);
//! - a `Map` / `Set` (`Map(1) { 'a' => 1 }`), a typed array
//!   (`Uint8Array(2) [ 1, 2 ]`) or a `Buffer` (`<Buffer 01 02>`), a `Date`
//!   and a `Number` / `String` / `Boolean` / `BigInt` wrapper, each with no
//!   own property;
//! - cycles inside the value (`<ref *1>` / `[Circular *1]`) when the whole
//!   value is formatted here.
//!
//! The prototype chain of each object is walked for what the JS formatter
//! would read from it — the constructor name (`getConstructorName`, its
//! `instanceof` check included), the `Symbol.toStringTag`, the custom
//! inspector, `Symbol.iterator`, `Error.prototype` — and anything that
//! could run code (a proxy, an accessor on the way, a custom
//! `Symbol.hasInstance`) makes it give up. For anything else (an error, a
//! function, a proxy, a WeakMap, ...) it gives up before producing
//! anything, and the JS formatter takes the value (calling back here for
//! each child). The values a failed attempt passed through are remembered
//! for the rest of that `inspect` call, so a large tree with one exotic leaf
//! is not tried again level by level.

use alloc::format;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;

use crate::heap::Handle;
use crate::nanbox::{NanBox, Unpacked};
use crate::nbexec::{Ctx, Interp};
use crate::shape::Shape;

/// The layouts whose key plans are remembered.
const PLAN_CAP: usize = 32;

/// The longest prototype chain walked.
const CHAIN_MAX: usize = 64;

/// The classes `js/inspect.js` gives Node's own inspectors
/// (`webInspectors`): their instances are left to it.
const WEB_CLASSES: [&str; 8] = [
    "URL",
    "URLSearchParams",
    "AbortSignal",
    "AbortController",
    "Blob",
    "File",
    "TextEncoder",
    "Headers",
];

/// How many bytes `<Buffer ..>` shows.
const BUFFER_SHOWN: usize = 50;

/// A layout's key slots and printed `name: ` prefixes.
type Keys = (Rc<[u32]>, Rc<[String]>);

/// How the objects of one layout print: each key's slot and its printed
/// `name: ` prefix; `None` when the layout is not one the plan path takes.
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

/// `Object.prototype`, `Array.prototype`, `Object`, `Array` and
/// `Error.prototype` (as persistent slots, which a moving collection
/// updates), the storage keys of `Symbol.toStringTag`, `Symbol.iterator`
/// and `Symbol.hasInstance`, and the custom inspector symbol with its key.
struct Intrinsics {
    slots: [u32; 5],
    tag: Rc<str>,
    iter: Rc<str>,
    has_instance: Rc<str>,
    custom: Option<(NanBox, Rc<str>)>,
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
    /// Whether the `getters` option is on (getters are then called).
    getters: bool,
}

/// The intrinsic prototypes, whether objects over them qualify for the
/// plan path, and the keys the chain walks look for.
struct Env {
    obj_proto: Handle,
    arr_proto: Handle,
    err_proto: Option<Handle>,
    obj_ok: bool,
    arr_ok: bool,
    tag: Rc<str>,
    iter: Rc<str>,
    has_instance: Rc<str>,
    /// The custom inspector's key, when custom inspectors are on.
    custom: Option<Rc<str>>,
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
    if interp.realm().type_of_value(value) != "object" {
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
    let js_seen = seen.len();
    let mut f = Fmt {
        interp,
        env,
        opts,
        plans: &mut st.plans,
        failed: &mut st.failed,
        stack: seen,
        js_seen,
        circular: Vec::new(),
        current_depth: None,
        protos_indexless: None,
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
    let truthy = |k: &str| realm.get_property(ctx, k).is_some_and(|v| realm.truthy(v));
    let custom = truthy("customInspect");
    let getters = truthy("getters");
    Some((
        Opts {
            depth,
            break_length,
            max_array,
            max_string,
            compact,
            getters,
        },
        indent as usize,
        seen,
        custom,
    ))
}

/// The intrinsic prototypes, and whether plain objects / arrays over them
/// print as the plan path prints them. `custom`: the custom-inspector
/// symbol, when custom inspectors are on.
fn make_env(
    interp: &mut Interp,
    cache: &mut Option<Intrinsics>,
    custom: Option<NanBox>,
) -> Option<Env> {
    if cache.is_none() {
        let tag = interp.well_known_symbol("toStringTag");
        let iter = interp.well_known_symbol("iterator");
        let has_instance = interp.well_known_symbol("hasInstance");
        let found = [
            NanBox::handle(interp.intrinsic_proto("Object")?.to_raw()),
            NanBox::handle(interp.intrinsic_proto("Array")?.to_raw()),
            interp.intrinsic_global("Object")?,
            interp.intrinsic_global("Array")?,
            interp
                .intrinsic_proto("Error")
                .map_or_else(NanBox::undefined, |h| NanBox::handle(h.to_raw())),
        ];
        *cache = Some(Intrinsics {
            slots: found.map(|v| interp.persist(v)),
            tag: interp.member_key(tag).into(),
            iter: interp.member_key(iter).into(),
            has_instance: interp.member_key(has_instance).into(),
            custom: None,
        });
    }
    let intr = cache.as_mut()?;
    let custom = match custom {
        Some(c) if c.as_handle().is_some() => {
            if intr.custom.as_ref().is_none_or(|(s, _)| *s != c) {
                intr.custom = Some((c, interp.member_key(c).into()));
            }
            intr.custom.as_ref().map(|(_, k)| Rc::clone(k))
        }
        Some(_) => return None,
        None => None,
    };
    let [obj_proto, arr_proto, obj_ctor, arr_ctor, err_proto] = intr
        .slots
        .map(|i| interp.persistent(i).unwrap_or_else(NanBox::undefined));
    let obj_proto = Handle::from_raw(obj_proto.as_handle()?);
    let arr_proto = Handle::from_raw(arr_proto.as_handle()?);
    let err_proto = err_proto.as_handle().map(Handle::from_raw);
    let (tag, iter) = (&intr.tag, &intr.iter);
    let realm = interp.realm();
    let lacks = |p: Handle| {
        !realm.has_own(p, tag) && custom.as_deref().is_none_or(|c| !realm.has_own(p, c))
    };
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
        err_proto,
        obj_ok,
        arr_ok,
        tag: Rc::clone(&intr.tag),
        iter: Rc::clone(&intr.iter),
        has_instance: Rc::clone(&intr.has_instance),
        custom,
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
    /// How many of `stack`'s entries are the JS formatter's: a cycle is
    /// formatted here only when there are none (the whole value is ours).
    js_seen: usize,
    /// The objects a `[Circular *n]` points at, with their `n`.
    circular: Vec<(u64, usize)>,
    /// `ctx.currentDepth` as `formatRaw` leaves it (`None`: untouched).
    current_depth: Option<f64>,
    /// Whether neither `Array.prototype` nor `Object.prototype` has an
    /// index property (so reading a hole gives `undefined`), once known.
    protos_indexless: Option<bool>,
}

/// What the JS formatter's `getConstructorName` (`None`: a null-prototype
/// chain) and `Symbol.toStringTag` read give for an object.
struct Class {
    ctor: Option<String>,
    tag: String,
}

impl Class {
    /// `getPrefix(constructor, tag, fallback, size)`.
    fn prefix(&self, fallback: &str, size: &str) -> String {
        let tag = self.tag.as_str();
        match &self.ctor {
            None if !tag.is_empty() && fallback != tag => {
                format!("[{fallback}{size}: null prototype] [{tag}] ")
            }
            None => format!("[{fallback}{size}: null prototype] "),
            Some(c) if !tag.is_empty() && c != tag => format!("{c}{size} [{tag}] "),
            Some(c) => format!("{c}{size} "),
        }
    }

    /// The text of an object past `depth`: `[Foo]`, or the null-prototype
    /// prefix bare.
    fn cut(&self) -> String {
        let mut p = self.prefix("Object", "");
        p.pop();
        if self.ctor.is_some() {
            format!("[{p}]")
        } else {
            p
        }
    }
}

/// What the walk of an object's prototype chain found.
struct Chain {
    class: Class,
    /// `Symbol.iterator in value`.
    iter: bool,
    /// Whether `Error.prototype` is on the chain (`value instanceof Error`).
    error: bool,
    /// The first `constructor` data property's value on the chain (what
    /// `value.constructor` reads), if it is reached with no accessor.
    first_ctor: Option<NanBox>,
}

/// An own property: its value, or the text of an accessor.
enum Prop {
    Value(NanBox),
    Text(&'static str),
}

/// An object's own enumerable properties.
enum Props {
    /// Slots of a key plan, read from an object of layout `shape`.
    Plan(Rc<Shape>, Rc<[u32]>, Rc<[String]>),
    /// Printed `name: ` prefixes and properties.
    List(Vec<(String, Prop)>),
}

/// An entry of an array's output.
enum Item {
    Elem(NanBox),
    Holes(usize),
    More(usize),
}

/// What a value is, for the fast path.
enum Kind {
    /// An ordinary object (its class `None` for a plain `Object` one).
    Object(Option<Class>, Props),
    Array(usize),
    Coll(Class, bool),
    Typed(Class, &'static str, u8, usize),
    /// A wrapper: the text around its primitive.
    Boxed(String, NanBox, String),
    /// Formatted whole (a `Date`, a `Buffer`).
    Text(String),
    /// An error: its class, `formatError`'s text and the properties shown
    /// after it.
    Error(Class, String, Vec<(String, Prop)>),
}

impl Fmt<'_> {
    /// `formatValue(ctx, v, recurse)` with `ctx.indentationLvl` at `indent`;
    /// `None` when `v` is not one the fast path takes.
    fn value(&mut self, v: NanBox, recurse: f64, indent: usize) -> Option<String> {
        if let Some(s) = self.primitive(v, indent) {
            return Some(s);
        }
        let raw = v.as_handle()?;
        if self.interp.realm().type_of_value(v) == "object" {
            return self.object(Handle::from_raw(raw), recurse, indent);
        }
        None
    }

    /// `formatPrimitive` of a primitive other than a symbol.
    fn primitive(&self, v: NanBox, indent: usize) -> Option<String> {
        match v.unpack() {
            Unpacked::Number(n) => return Some(number_text(n)),
            Unpacked::Bool(b) => return Some(String::from(if b { "true" } else { "false" })),
            Unpacked::Undefined => return Some(String::from("undefined")),
            Unpacked::Null => return Some(String::from("null")),
            _ => {}
        }
        let h = Handle::from_raw(v.as_handle()?);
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
            _ => None,
        }
    }

    /// `formatValue` of the object at `h` (see [`kind`](Self::kind)).
    fn object(&mut self, h: Handle, recurse: f64, indent: usize) -> Option<String> {
        let raw = h.to_raw();
        if self.stack.contains(&raw) {
            if self.js_seen != 0 {
                return None;
            }
            let n = match self.circular.iter().find(|(r, _)| *r == raw) {
                Some(&(_, n)) => n,
                None => {
                    let n = self.circular.len() + 1;
                    self.circular.push((raw, n));
                    n
                }
            };
            return Some(format!("[Circular *{n}]"));
        }
        if self.failed.contains(&raw) || crate::stack::exhausted() {
            return None;
        }
        let r = match self.kind(h) {
            Some(kind) => self.object_of(h, kind, recurse, indent),
            None => None,
        };
        if r.is_none() {
            self.failed.push(raw);
        }
        r
    }

    /// What `h` is, when the fast path takes it.
    fn kind(&mut self, h: Handle) -> Option<Kind> {
        let realm = self.interp.realm();
        // (Neither a plain array nor a keyed object is a proxy or
        // host-exotic.)
        if let Some(proto) = realm.json_plain_array(h) {
            if !self.env.arr_ok || proto != Some(self.env.arr_proto) {
                return None;
            }
            return Some(Kind::Array(realm.array_length(h)?));
        }
        // (An object whose layout has a key plan holds no internal slot, so
        // it has no builtin kind.)
        if realm.is_object_cell(h)
            && let Some(shape) = realm.plain_keyed_shape(h)
        {
            let shape = Rc::clone(shape);
            if let Some(keys) = self.plan(h, &shape) {
                return self.ordinary(h, Some((shape, keys)));
            }
        }
        let realm = self.interp.realm();
        if realm.proxy_at(h).is_some() || realm.is_host_exotic(h) {
            return None;
        }
        let v = NanBox::handle(h.to_raw());
        match self.interp.inspect_kind(v) {
            None => self.ordinary(h, None),
            Some("Map") => self.collection(h, false),
            Some("Set") => self.collection(h, true),
            Some("Date") => self.date(h),
            Some(k @ ("Number" | "String" | "Boolean" | "BigInt")) => self.boxed(h, k),
            Some(k) if k.len() > 5 && k.ends_with("Array") && k != "Array" => self.typed(h, k),
            Some("Error") if self.interp.realm().is_object_cell(h) => {
                let chain = self.chain(h, None)?;
                self.error(h, chain)
            }
            _ => None,
        }
    }

    /// An ordinary object (no builtin kind); `plan`: its layout and key
    /// plan, when it has one.
    fn ordinary(&mut self, h: Handle, plan: Option<(Rc<Shape>, Keys)>) -> Option<Kind> {
        let realm = self.interp.realm();
        if !realm.is_object_cell(h)
            || realm.is_function_proto_intrinsic(h)
            || self.interp.is_mapped_arguments(h)
        {
            return None;
        }
        let proto = realm.object_proto(h);
        let class = if self.env.obj_ok && proto == Some(self.env.obj_proto) && plan.is_some() {
            None
        } else {
            let chain = self.chain(h, None)?;
            if self.env.custom.is_some() && proto.is_some() && !self.web_safe(chain.first_ctor)? {
                return None;
            }
            if chain.error {
                return self.error(h, chain);
            }
            Some(chain.class)
        };
        let props = match plan {
            Some((shape, (slots, names))) => Props::Plan(shape, slots, names),
            None => self.props(h)?,
        };
        Some(Kind::Object(class, props))
    }

    /// An error (`isError`): `formatError`'s text, with the own enumerable
    /// properties it does not repeat and its `cause` / `errors` after it;
    /// `None` when a read on the way could run code (an accessor, a proxy,
    /// a trace `Error.prepareStackTrace` would render).
    fn error(&mut self, h: Handle, chain: Chain) -> Option<Kind> {
        let realm = self.interp.realm();
        if !realm.is_object_cell(h) || realm.proxy_at(h).is_some() {
            return None;
        }
        // `getKeys`: own enumerable keys, strings then symbols.
        let mut keys: Vec<(String, String, Prop)> = Vec::new();
        let mut syms = Vec::new();
        for k in realm.object_keys_with_symbols(h) {
            if k.starts_with(crate::shape::SYMBOL_KEY_PREFIX) {
                syms.push(k);
            } else if k.starts_with('\0') {
                return None;
            } else {
                let p = self.prop(h, &k)?;
                keys.push((key_name(&k), k, p));
            }
        }
        for k in syms {
            let id = k[crate::shape::SYMBOL_KEY_PREFIX.len()..]
                .parse::<u64>()
                .ok()?;
            let sym = realm.symbol_for_id(id)?;
            let text = String::from_utf8(realm.symbol_descriptive_wtf8(sym)?).ok()?;
            let mut name = String::from("[");
            escape_key(&mut name, &text);
            name.push_str("]: ");
            let p = self.prop(h, &k)?;
            keys.push((name, k, p));
        }
        let interp = &*self.interp;
        let name = match interp.data_without_code(h, "name")?.unpack() {
            Unpacked::Undefined | Unpacked::Null => String::from("Error"),
            _ => self.plain_text(interp.data_without_code(h, "name")?)?,
        };
        // (Only a string message moves where the frames are looked for; a
        // primitive other one is converted, an object's conversion could run
        // code.)
        let message = interp.data_without_code(h, "message")?;
        let message = match message.unpack() {
            _ if self.interp.realm().type_of_value(message) == "string" => {
                Some(self.plain_text(message)?)
            }
            _ if message.as_handle().is_some() => return None,
            _ => None,
        };
        let mut stack = self.stack_string(h)?;
        // (`removeDuplicateErrorKeys`: the name, message or stack own keys
        // whose text the stack includes.)
        let mut kept = Vec::with_capacity(keys.len());
        for (n, k, p) in keys {
            if matches!(k.as_str(), "name" | "message" | "stack") {
                // (`err[key]` would run an accessor.)
                let Prop::Value(v) = p else {
                    return None;
                };
                if v.as_handle().is_some() && self.interp.realm().type_of_value(v) != "string" {
                    return None;
                }
                if stack.contains(self.plain_text(v)?.as_str()) {
                    continue;
                }
                kept.push((n, k, Prop::Value(v)));
            } else {
                kept.push((n, k, p));
            }
        }
        let mut keys = kept;
        // `cause` (also inherited or hidden) and an `errors` array.
        let mut has_cause = false;
        {
            let realm = self.interp.realm();
            let mut link = Some(h);
            for _ in 0..CHAIN_MAX {
                let Some(o) = link else { break };
                if realm.proxy_at(o).is_some() || realm.is_host_exotic(o) {
                    return None;
                }
                if realm.has_own(o, "cause") {
                    has_cause = true;
                    break;
                }
                link = realm.object_proto(o);
            }
            if link.is_some() && !has_cause {
                return None;
            }
        }
        if has_cause && !keys.iter().any(|(_, k, _)| k == "cause") {
            keys.push(self.extra_key(h, "cause")?);
        }
        let errors = self.interp.data_without_code(h, "errors")?;
        if errors
            .as_handle()
            .is_some_and(|e| self.interp.realm().is_array(Handle::from_raw(e)))
            && !keys.iter().any(|(_, k, _)| k == "errors")
        {
            keys.push(self.extra_key(h, "errors")?);
        }
        stack = improve_stack(stack, &chain.class, &name);
        // (`(message && stack.indexOf(message)) || -1`: a message found at 0
        // counts as not found.)
        let pos = match &message {
            Some(m) if !m.is_empty() => match stack.find(m.as_str()) {
                Some(0) | None => 0,
                Some(i) => i + m.len(),
            },
            _ => 0,
        };
        match stack
            .get(pos..)
            .and_then(|t| t.find("\n    at"))
            .map(|i| i + pos)
        {
            None => {
                stack.insert(0, '[');
                stack.push(']');
            }
            Some(at) => {
                let mut frames: Vec<String> =
                    stack[at + 1..].split('\n').map(String::from).collect();
                self.cause_frames(h, &mut frames)?;
                stack.truncate(at);
                for f in frames {
                    stack.push('\n');
                    stack.push_str(&f);
                }
            }
        }
        let list = keys.into_iter().map(|(n, _, p)| (n, p)).collect();
        Some(Kind::Error(chain.class, stack, list))
    }

    /// The text `String(v)` gives for a primitive `v` with no code run.
    fn plain_text(&self, v: NanBox) -> Option<String> {
        let realm = self.interp.realm();
        match v.unpack() {
            Unpacked::Number(n) => Some(number_text(n)),
            Unpacked::Bool(b) => Some(String::from(if b { "true" } else { "false" })),
            Unpacked::Undefined => Some(String::from("undefined")),
            Unpacked::Null => Some(String::from("null")),
            _ if realm.type_of_value(v) == "string" => {
                let bytes = realm.string_bytes(Handle::from_raw(v.as_handle()?))?;
                String::from_utf8(bytes).ok()
            }
            _ => None,
        }
    }

    /// `stackString(err)`: its `stack` when truthy (as a string), else
    /// `Error.prototype.toString` of it.
    fn stack_string(&mut self, h: Handle) -> Option<String> {
        let s = self.interp.stack_without_code(h)?;
        let truthy = self.interp.realm().truthy(s);
        if truthy {
            if self.interp.realm().type_of_value(s) == "object"
                || self.interp.realm().type_of_value(s) == "function"
            {
                return None;
            }
            return self.plain_text(s);
        }
        let interp = &*self.interp;
        let name = interp.data_without_code(h, "name")?;
        let msg = interp.data_without_code(h, "message")?;
        let name = if name.is_undefined() {
            String::from("Error")
        } else {
            self.plain_text(name)?
        };
        let msg = if msg.is_undefined() {
            String::new()
        } else {
            self.plain_text(msg)?
        };
        Some(if name.is_empty() {
            msg
        } else if msg.is_empty() {
            name
        } else {
            format!("{name}: {msg}")
        })
    }

    /// The `cause` or `errors` key `formatError` adds: own (hidden: `[k]`)
    /// or inherited (as an enumerable data property).
    fn extra_key(&self, h: Handle, k: &str) -> Option<(String, String, Prop)> {
        let realm = self.interp.realm();
        if realm.has_own(h, k) {
            let p = self.prop(h, k)?;
            let mut n = String::from("[");
            escape_key(&mut n, k);
            n.push_str("]: ");
            // (An enumerable own one is listed already.)
            return Some((n, String::from(k), p));
        }
        let v = self.interp.data_without_code(h, k)?;
        Some((key_name(k), String::from(k), Prop::Value(v)))
    }

    /// `stackFrames`: the frames an error's cause shares with it (four or
    /// more in a row) folded into `... n lines matching cause stack trace
    /// ...`.
    fn cause_frames(&mut self, h: Handle, frames: &mut Vec<String>) -> Option<()> {
        let cause = self.interp.data_without_code(h, "cause")?;
        let Some(c) = cause
            .as_handle()
            .map(Handle::from_raw)
            .filter(|_| self.interp.realm().type_of_value(cause) == "object")
        else {
            return Some(());
        };
        if !self.is_error(c)? {
            return Some(());
        }
        let cs = self.stack_string(c)?;
        let Some(at) = cs.find("\n    at") else {
            return Some(());
        };
        let theirs: Vec<&str> = cs[at + 1..].split('\n').collect();
        if let Some((len, offset)) = identical_range(frames, &theirs) {
            let skipped = len - 2;
            let msg = format!("    ... {skipped} lines matching cause stack trace ...");
            frames.splice(offset + 1..offset + 1 + skipped, [msg]);
        }
        Some(())
    }

    /// `isError(v, kindOf(v))`: an error's internal slot, or
    /// `Error.prototype` on its chain; `None` when the walk meets a proxy.
    fn is_error(&self, h: Handle) -> Option<bool> {
        let realm = self.interp.realm();
        if realm.has_own(h, crate::nbexec::ERROR_DATA) {
            return Some(true);
        }
        let mut link = Some(h);
        for _ in 0..CHAIN_MAX {
            let Some(o) = link else {
                return Some(false);
            };
            if realm.proxy_at(o).is_some() {
                return None;
            }
            if Some(o) == self.env.err_proto {
                return Some(true);
            }
            link = realm.object_proto(o);
        }
        None
    }

    /// Whether `webInspector` finds no inspector for an object whose
    /// `proto.constructor` is `ctor`; `None` when that read could run code.
    fn web_safe(&self, ctor: Option<NanBox>) -> Option<bool> {
        let Some(c) = ctor else {
            return Some(true);
        };
        if self.interp.realm().type_of_value(c) != "function" {
            return Some(true);
        }
        match self.fn_name(c)? {
            Some(name) => Some(!WEB_CLASSES.contains(&name.as_str())),
            None => Some(true),
        }
    }

    /// The own `name` of the function `c` when it is a string data
    /// property; `Some(None)` when it is another value; `None` when it is an
    /// accessor or missing (a read would run code or walk further).
    fn fn_name(&self, c: NanBox) -> Option<Option<String>> {
        self.interp
            .inspect_fn_name(Handle::from_raw(c.as_handle()?))
    }

    /// Walks the prototype chain of `h` for its constructor name, tag,
    /// iterator, custom inspector and `Error.prototype` (see [`Chain`]);
    /// `None` when a step could run code or the JS formatter must take it.
    /// `typed`: the typed-array kind name the intrinsic tag getter gives.
    fn chain(&mut self, h: Handle, typed: Option<&str>) -> Option<Chain> {
        let mut ctor: Option<Option<String>> = None;
        let mut tag: Option<String> = None;
        let mut iter = false;
        let mut error = false;
        let mut first_ctor: Option<Option<NanBox>> = None;
        let mut first: Option<Option<Handle>> = None;
        let mut link = Some(h);
        let mut n = 0;
        while let Some(o) = link {
            n += 1;
            if n > CHAIN_MAX {
                return None;
            }
            let realm = self.interp.realm();
            if realm.proxy_at(o).is_some() || realm.is_host_exotic(o) {
                return None;
            }
            if Some(o) == self.env.err_proto {
                error = true;
            }
            if let Some(c) = &self.env.custom
                && realm.has_own(o, c)
            {
                return None;
            }
            if tag.is_none() && realm.has_own(o, &self.env.tag) {
                if o == h {
                    return None;
                }
                if let Some((g, _)) = realm.accessor(o, &self.env.tag) {
                    match typed {
                        Some(k) if self.interp.is_typed_array_tag_getter(g) => {
                            tag = Some(String::from(k));
                        }
                        _ => return None,
                    }
                } else {
                    let t = realm.get_property(o, &self.env.tag)?;
                    tag = Some(if realm.type_of_value(t) == "string" {
                        realm.string_value(Handle::from_raw(t.as_handle()?))?
                    } else {
                        String::new()
                    });
                }
            }
            if !iter && realm.has_own(o, &self.env.iter) {
                iter = true;
            }
            if realm.has_own(o, "constructor") {
                let data = if realm.accessor(o, "constructor").is_some() {
                    None
                } else {
                    realm.get_property(o, "constructor")
                };
                if first_ctor.is_none() && o != h {
                    first_ctor = Some(data);
                }
                if ctor.is_none()
                    && let Some(c) = data
                    && let Some(name) = self.ctor_name(c, h)?
                {
                    ctor = Some(Some(name));
                }
            }
            let next = self.interp.realm().object_proto(o);
            if first.is_none() {
                first = Some(next);
            }
            link = next;
        }
        let ctor = match ctor {
            Some(c) => c,
            // (`getConstructorName`'s `<Complex prototype>` forms are the
            // JS formatter's.)
            None if first == Some(None) => None,
            None => return None,
        };
        Some(Chain {
            class: Class {
                ctor,
                tag: tag.unwrap_or_default(),
            },
            iter,
            error,
            // (An accessor `constructor` first: `None`, giving up.)
            first_ctor: match first_ctor {
                Some(Some(c)) => Some(c),
                Some(None) => return None,
                None => None,
            },
        })
    }

    /// The name `getConstructorName` takes from the `constructor` data
    /// property `c` of a link of `h`'s chain: `Some(None)` when it skips
    /// it, `None` when the check could run code.
    fn ctor_name(&mut self, c: NanBox, h: Handle) -> Option<Option<String>> {
        if self.interp.realm().type_of_value(c) != "function" {
            return Some(None);
        }
        let Some(name) = self.fn_name(c)? else {
            // (`String(name)` of a non-string name: the JS formatter's.)
            return None;
        };
        if name.is_empty() {
            return Some(None);
        }
        Some(
            self.instance_of(h, Handle::from_raw(c.as_handle()?))?
                .then_some(name),
        )
    }

    /// `h instanceof c` with the intrinsic `Symbol.hasInstance`; `None`
    /// when the check could run code.
    fn instance_of(&mut self, h: Handle, c: Handle) -> Option<bool> {
        {
            let realm = self.interp.realm();
            if realm.has_own(c, crate::nbexec::BOUND_TARGET) {
                return None;
            }
            let mut link = Some(c);
            let mut n = 0;
            while let Some(l) = link {
                n += 1;
                if n > CHAIN_MAX || realm.proxy_at(l).is_some() {
                    return None;
                }
                if realm.is_function_proto_intrinsic(l) {
                    break;
                }
                if realm.has_own(l, &self.env.has_instance) {
                    return None;
                }
                link = realm.object_proto(l);
            }
        }
        if self.interp.realm().fn_owes_proto(c) {
            self.interp.realm_mut().materialize_fn_proto(c);
        }
        let realm = self.interp.realm();
        if realm.accessor(c, "prototype").is_some() {
            return None;
        }
        let Some(p) = realm
            .get_property(c, "prototype")
            .and_then(NanBox::as_handle)
        else {
            return Some(false);
        };
        let mut link = realm.object_proto(h);
        let mut n = 0;
        while let Some(l) = link {
            n += 1;
            if n > CHAIN_MAX || realm.proxy_at(l).is_some() {
                return None;
            }
            if l.to_raw() == p {
                return Some(true);
            }
            link = realm.object_proto(l);
        }
        Some(false)
    }

    /// Whether `h` has no own enumerable property (string or symbol keyed;
    /// a string wrapper's indices aside).
    fn no_own_keys(&self, h: Handle) -> bool {
        let realm = self.interp.realm();
        if realm.is_object_cell(h) {
            realm.object_keys_with_symbols(h).is_empty()
        } else {
            realm.aux_named_keys(h).is_empty() && realm.aux_enumerable_symbol_keys(h).is_empty()
        }
    }

    /// A `Map` (`set`: a `Set`) with no own property.
    fn collection(&mut self, h: Handle, set: bool) -> Option<Kind> {
        if self.interp.realm().collection_is_weak(h) || !self.no_own_keys(h) {
            return None;
        }
        let chain = self.chain(h, None)?;
        if !chain.iter && chain.class.ctor.is_some() {
            return None;
        }
        Some(Kind::Coll(chain.class, set))
    }

    /// A typed array (of kind name `k`) with no own property: `<Buffer ..>`
    /// for a `Buffer` (custom inspectors on), `Uint8Array(n) [ .. ]` else.
    fn typed(&mut self, h: Handle, k: &'static str) -> Option<Kind> {
        if !self.no_own_keys(h) {
            return None;
        }
        let chain = self.chain(h, Some(k))?;
        let realm = self.interp.realm();
        let len = realm.typed_len(h).unwrap_or(0);
        if self.env.custom.is_some() && k == "Uint8Array" && self.is_buffer(h)? {
            let name = match chain.first_ctor {
                Some(c) if realm.type_of_value(c) == "function" => {
                    self.fn_name(c)?.unwrap_or_else(|| String::from("Buffer"))
                }
                _ => String::from("Buffer"),
            };
            let v = NanBox::handle(h.to_raw());
            let bytes = self.interp.inspect_view_bytes(v, BUFFER_SHOWN)?;
            let mut s = format!("<{name} ");
            for (i, b) in bytes.iter().enumerate() {
                if i != 0 {
                    s.push(' ');
                }
                s.push_str(&format!("{b:02x}"));
            }
            if len > BUFFER_SHOWN {
                let more = len - BUFFER_SHOWN;
                s.push_str(&format!(
                    " ... {more} more byte{}",
                    if more > 1 { "s" } else { "" }
                ));
            }
            s.push('>');
            return Some(Kind::Text(s));
        }
        if !chain.iter && chain.class.ctor.is_some() {
            return None;
        }
        let kind = self.interp.realm().typed_kind(h)?;
        Some(Kind::Typed(chain.class, k, kind, len))
    }

    /// `isBuffer`: whether `globalThis.Buffer.prototype` is on `h`'s chain;
    /// `None` when reading it could run code.
    fn is_buffer(&self, h: Handle) -> Option<bool> {
        let realm = self.interp.realm();
        let g = self.interp.global_object()?;
        if realm.accessor(g, "Buffer").is_some() {
            return None;
        }
        let Some(b) = realm.get_property(g, "Buffer") else {
            return Some(false);
        };
        if realm.type_of_value(b) != "function" {
            return Some(false);
        }
        let bh = Handle::from_raw(b.as_handle()?);
        if realm.accessor(bh, "prototype").is_some() {
            return None;
        }
        let p = realm.get_property(bh, "prototype")?;
        let mut link = realm.object_proto(h);
        while let Some(l) = link {
            if NanBox::handle(l.to_raw()) == p {
                return Some(true);
            }
            link = realm.object_proto(l);
        }
        Some(false)
    }

    /// A `Date` with no own property: its ISO text.
    fn date(&mut self, h: Handle) -> Option<Kind> {
        if !self.no_own_keys(h) {
            return None;
        }
        let chain = self.chain(h, None)?;
        let t = self.interp.realm().date_at(h)?;
        let base = if t.is_nan() {
            String::from("Invalid Date")
        } else {
            crate::realm::date_to_iso(t)
        };
        let prefix = chain.class.prefix("Date", "");
        Some(Kind::Text(if prefix == "Date " {
            base
        } else {
            prefix + &base
        }))
    }

    /// A `Number` / `String` / `Boolean` / `BigInt` wrapper (kind `k`) with
    /// no own property: `[Number: 3]`.
    fn boxed(&mut self, h: Handle, k: &str) -> Option<Kind> {
        if !self.no_own_keys(h) {
            return None;
        }
        let chain = self.chain(h, None)?;
        if chain.error {
            return None;
        }
        let prim = self.interp.inspect_boxed(NanBox::handle(h.to_raw()))?;
        let mut s = format!("[{k}");
        match &chain.class.ctor {
            Some(c) if c == k => {}
            Some(c) => s.push_str(&format!(" ({c})")),
            None => s.push_str(" (null prototype)"),
        }
        s.push_str(": ");
        let mut tail = String::from("]");
        let tag = &chain.class.tag;
        if !tag.is_empty() && chain.class.ctor.as_deref() != Some(tag.as_str()) {
            tail.push_str(&format!(" [{tag}]"));
        }
        Some(Kind::Boxed(s, prim, tail))
    }

    /// The own enumerable properties of the ordinary object `h`: string
    /// keys first, then symbols, accessors printed as the JS formatter
    /// prints them with no `getters` option.
    fn props(&self, h: Handle) -> Option<Props> {
        let realm = self.interp.realm();
        let keys = realm.object_keys_with_symbols(h);
        let mut out = Vec::with_capacity(keys.len());
        let mut syms = Vec::new();
        for k in &keys {
            if k.starts_with(crate::shape::SYMBOL_KEY_PREFIX) {
                syms.push(k);
            } else if k.starts_with('\0') {
                return None;
            } else {
                out.push((key_name(k), self.prop(h, k)?));
            }
        }
        for k in syms {
            let id = k[crate::shape::SYMBOL_KEY_PREFIX.len()..]
                .parse::<u64>()
                .ok()?;
            let sym = realm.symbol_for_id(id)?;
            // (A lone surrogate is no UTF-8: the JS formatter's.)
            let text = String::from_utf8(realm.symbol_descriptive_wtf8(sym)?).ok()?;
            let mut name = String::from("[");
            escape_key(&mut name, &text);
            name.push_str("]: ");
            out.push((name, self.prop(h, k)?));
        }
        Some(Props::List(out))
    }

    /// The own property `k` of `h` as `formatProperty` shows it.
    fn prop(&self, h: Handle, k: &str) -> Option<Prop> {
        let realm = self.interp.realm();
        if let Some((g, s)) = realm.accessor(h, k) {
            let (g, s) = (!g.is_undefined(), !s.is_undefined());
            if g && self.opts.getters {
                return None;
            }
            return Some(Prop::Text(match (g, s) {
                (true, true) => "[Getter/Setter]",
                (true, false) => "[Getter]",
                (false, true) => "[Setter]",
                (false, false) => "undefined",
            }));
        }
        Some(Prop::Value(realm.get_property(h, k)?))
    }

    /// The key plan of a plain-layout object (see [`plan_keys`](Self::plan_keys)).
    fn plan(&mut self, h: Handle, shape: &Rc<Shape>) -> Option<Keys> {
        let at = match self.plans.iter().position(|p| Rc::ptr_eq(&p.shape, shape)) {
            Some(at) => at,
            None => {
                let keys = self.plan_keys(h, shape);
                if self.plans.len() >= PLAN_CAP {
                    self.plans.remove(0);
                }
                self.plans.push(KeyPlan {
                    shape: Rc::clone(shape),
                    keys,
                });
                self.plans.len() - 1
            }
        };
        let (slots, names) = self.plans[at].keys.as_ref()?;
        Some((Rc::clone(slots), Rc::clone(names)))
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

    /// Whether neither `Array.prototype` nor `Object.prototype` holds an
    /// index property.
    fn protos_indexless(&mut self) -> bool {
        if let Some(b) = self.protos_indexless {
            return b;
        }
        let realm = self.interp.realm();
        let b = realm.array_length(self.env.arr_proto) == Some(0)
            && realm
                .aux_all_keys(self.env.arr_proto)
                .iter()
                .all(|k| !is_index(k))
            && realm
                .own_property_names(self.env.obj_proto)
                .is_some_and(|ks| ks.iter().all(|k| !is_index(k)));
        self.protos_indexless = Some(b);
        b
    }

    /// The `<ref *n> ` base of `h`, when a cycle points at it.
    fn base(&self, h: Handle) -> String {
        match self.circular.iter().find(|(r, _)| *r == h.to_raw()) {
            Some((_, n)) => format!("<ref *{n}>"),
            None => String::new(),
        }
    }

    fn object_of(&mut self, h: Handle, kind: Kind, recurse: f64, indent: usize) -> Option<String> {
        let depth_cut = self.opts.depth.is_some_and(|d| recurse > d);
        match kind {
            Kind::Text(s) => Some(s),
            // (`getBoxedBase` passes `ctx`: a long string splits at its level.)
            Kind::Boxed(head, prim, tail) => Some(head + &self.primitive(prim, indent)? + &tail),
            Kind::Object(class, props) => {
                let class =
                    class.filter(|c| c.ctor.as_deref() != Some("Object") || !c.tag.is_empty());
                let open = match &class {
                    None => String::from("{"),
                    Some(c) => c.prefix("Object", "") + "{",
                };
                let cut = |class: &Option<Class>| match class {
                    None => String::from("[Object]"),
                    Some(c) => c.cut(),
                };
                let empty = match &props {
                    Props::Plan(_, slots, _) => slots.is_empty(),
                    Props::List(list) => list.is_empty(),
                };
                if empty {
                    return Some(open + "}");
                }
                if depth_cut {
                    return Some(cut(&class));
                }
                let rt = recurse + 1.0;
                let mut output;
                match props {
                    Props::Plan(shape, slots, names) => {
                        let mut vals = alloc::vec![NanBox::undefined(); slots.len()];
                        if !self
                            .interp
                            .realm()
                            .json_slots_under(h, &shape, &slots, &mut vals)
                        {
                            return None;
                        }
                        self.current_depth = Some(rt);
                        self.stack.push(h.to_raw());
                        output = Vec::with_capacity(vals.len());
                        for (v, name) in vals.into_iter().zip(names.iter()) {
                            let s = self.value(v, rt, indent + 2)?;
                            let mut e = String::with_capacity(name.len() + s.len());
                            e.push_str(name);
                            e.push_str(&s);
                            output.push(e);
                        }
                    }
                    Props::List(list) => {
                        self.current_depth = Some(rt);
                        self.stack.push(h.to_raw());
                        output = Vec::with_capacity(list.len());
                        for (mut e, p) in list {
                            match p {
                                Prop::Value(v) => e.push_str(&self.value(v, rt, indent + 2)?),
                                Prop::Text(t) => e.push_str(t),
                            }
                            output.push(e);
                        }
                    }
                }
                self.stack.pop();
                let base = self.base(h);
                Some(self.reduce(output, &base, &open, "}", None, rt, indent))
            }
            Kind::Error(class, mut text, list) => {
                if indent != 0 {
                    let mut sep = String::from("\n");
                    push_spaces(&mut sep, indent);
                    text = text.replace('\n', &sep);
                }
                if list.is_empty() {
                    return Some(text);
                }
                if depth_cut {
                    // (A null-prototype error is named by its engine class
                    // there: the JS formatter's.)
                    class.ctor.as_ref()?;
                    return Some(class.cut());
                }
                let rt = recurse + 1.0;
                self.current_depth = Some(rt);
                self.stack.push(h.to_raw());
                let mut output = Vec::with_capacity(list.len());
                for (mut e, p) in list {
                    match p {
                        Prop::Value(v) => e.push_str(&self.value(v, rt, indent + 2)?),
                        Prop::Text(t) => e.push_str(t),
                    }
                    output.push(e);
                }
                self.stack.pop();
                let mut base = self.base(h);
                if !base.is_empty() {
                    base.push(' ');
                }
                base.push_str(&text);
                Some(self.reduce(output, &base, "{", "}", None, rt, indent))
            }
            Kind::Coll(class, set) => {
                let size = self.interp.realm().collection_size(h)?;
                let prefix = class.prefix(if set { "Set" } else { "Map" }, &format!("({size})"));
                if size == 0 {
                    return Some(prefix + "{}");
                }
                if depth_cut {
                    return Some(class.cut());
                }
                let entries = self.interp.realm().collection_entries(h)?;
                let max = self.opts.max_array.max(0.0).min(size as f64) as usize;
                let rt = recurse + 1.0;
                self.current_depth = Some(rt);
                self.stack.push(h.to_raw());
                let mut output = Vec::with_capacity(max + 1);
                for &(k, v) in entries.iter().take(max) {
                    let mut s = self.value(k, rt, indent + 2)?;
                    if !set {
                        s.push_str(" => ");
                        s.push_str(&self.value(v, rt, indent + 2)?);
                    }
                    output.push(s);
                }
                self.stack.pop();
                if size > max {
                    output.push(more_items(size - max));
                }
                let base = self.base(h);
                Some(self.reduce(output, &base, &(prefix + "{"), "}", None, rt, indent))
            }
            Kind::Typed(class, name, kind, len) => {
                let prefix = class.prefix(name, &format!("({len})"));
                if len == 0 {
                    return Some(prefix + "[]");
                }
                if depth_cut {
                    return Some(class.cut());
                }
                let rt = recurse + 1.0;
                self.current_depth = Some(rt);
                let max = self.opts.max_array.max(0.0).min(len as f64) as usize;
                let el = crate::realm::typed_elem_size(kind);
                let bytes = self
                    .interp
                    .inspect_view_bytes(NanBox::handle(h.to_raw()), max * el)?;
                let mut output: Vec<String> = bytes
                    .chunks_exact(el)
                    .map(|e| match kind {
                        9 => format!("{}n", i64::from_le_bytes(e.try_into().unwrap_or([0; 8]))),
                        10 => format!("{}n", u64::from_le_bytes(e.try_into().unwrap_or([0; 8]))),
                        _ => number_text(crate::nbexec::decode_typed_element(kind, e)),
                    })
                    .collect();
                if output.len() != max {
                    return None;
                }
                if len > max {
                    output.push(more_items(len - max));
                }
                Some(self.reduce(output, "", &(prefix + "["), "]", Some(true), rt, indent))
            }
            Kind::Array(len) => {
                if len == 0 {
                    return Some(String::from("[]"));
                }
                if depth_cut {
                    return Some(String::from("[Array]"));
                }
                let max = self.opts.max_array.max(0.0).min(len as f64) as usize;
                let (items, pad) = self.array_items(h, len, max)?;
                let rt = recurse + 1.0;
                self.current_depth = Some(rt);
                self.stack.push(h.to_raw());
                let mut output = Vec::with_capacity(items.len());
                for item in items {
                    output.push(match item {
                        Item::Elem(v) => self.value(v, rt, indent + 2)?,
                        Item::Holes(n) => {
                            format!("<{n} empty item{}>", if n > 1 { "s" } else { "" })
                        }
                        Item::More(n) => more_items(n),
                    });
                }
                self.stack.pop();
                let pad = match pad {
                    Some(p) => p,
                    None if self.protos_indexless() => false,
                    None => return None,
                };
                let base = self.base(h);
                Some(self.reduce(output, &base, "[", "]", Some(pad), rt, indent))
            }
        }
    }

    /// The entries `formatArray` (or `formatSparse`, with holes) lists for
    /// the first `max` items of the plain array `h` of length `len`, and
    /// whether `groupArrayElements` pads them at the start (every value
    /// `value[i]` it looks at a number or bigint): `None` for the latter when
    /// it looks at a hole (its answer then depends on the prototypes).
    #[allow(clippy::type_complexity)]
    fn array_items(&self, h: Handle, len: usize, max: usize) -> Option<(Vec<Item>, Option<bool>)> {
        let realm = self.interp.realm();
        let e = realm.array_elements(h)?;
        let present = |i: usize| i < e.len() && !e[i].is_hole();
        let mut items = Vec::with_capacity(max + 1);
        let mut i = 0;
        while i < max && present(i) {
            items.push(Item::Elem(e[i]));
            i += 1;
        }
        if i < max {
            let mut index = i;
            let mut k = i;
            while items.len() < max {
                let Some(num) = (k..e.len()).find(|&j| present(j)) else {
                    break;
                };
                if num != index {
                    items.push(Item::Holes(num - index));
                    index = num;
                    if items.len() == max {
                        break;
                    }
                }
                items.push(Item::Elem(e[num]));
                index += 1;
                k = num + 1;
            }
            let remaining = len - index;
            if items.len() != max {
                if remaining > 0 {
                    items.push(Item::Holes(remaining));
                }
            } else if remaining > 0 {
                items.push(Item::More(remaining));
            }
        } else if len > max {
            items.push(Item::More(len - max));
        }
        let numeric = |v: NanBox| v.as_number().is_some() || realm.type_of_value(v) == "bigint";
        let mut pad = Some(true);
        if items.len() > 6 {
            for v in (0..items.len()).map(|i| e.get(i).filter(|x| !x.is_hole())) {
                let Some(&v) = v else {
                    pad = None;
                    break;
                };
                if !numeric(v) {
                    pad = Some(false);
                    break;
                }
            }
        }
        Some((items, pad))
    }

    /// `formatPrimitive` of a string (as UTF-16 code units).
    fn string(&self, units: &[u16], indent: usize) -> Option<String> {
        let mut value = units;
        let mut trailer = String::new();
        if (value.len() as f64) > self.opts.max_string {
            let keep = self.opts.max_string as usize;
            let more = value.len() - keep;
            value = &value[..keep];
            trailer = format!(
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

    /// `reduceToSingleString`; `pad`, for an array's entries (which may
    /// be grouped): whether grouped numbers are padded at the start.
    #[allow(clippy::too_many_arguments)]
    fn reduce(
        &self,
        mut output: Vec<String>,
        base: &str,
        open: &str,
        close: &str,
        pad: Option<bool>,
        rt: f64,
        indent: usize,
    ) -> String {
        if let Some(compact) = self.opts.compact
            && compact >= 1.0
        {
            let entries = output.len();
            if let Some(pad) = pad
                && entries > 6
            {
                output = self.group(output, indent, pad, compact);
            }
            if self.current_depth.unwrap_or(0.0) - rt < compact && entries == output.len() {
                let start = output.len() + indent + len16(open) + len16(base) + 10;
                if self.below_break_length(&output, start) && !base.contains('\n') {
                    let joined = output.join(", ");
                    if !joined.contains('\n') {
                        let mut s = String::with_capacity(joined.len() + base.len() + 8);
                        if !base.is_empty() {
                            s.push_str(base);
                            s.push(' ');
                        }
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
        if !base.is_empty() {
            s.push_str(base);
            s.push(' ');
        }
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

    /// `isBelowBreakLength` (the base checked by the caller).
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
        pad_start: bool,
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

/// `... n more item(s)`.
/// `improveStack`: the stack's head names the class (and the error's own
/// name when it differs), as `formatError` shows it.
fn improve_stack(stack: String, class: &Class, name: &str) -> String {
    let null_proto = class.ctor.is_none();
    let starts = stack.starts_with(name)
        && matches!(stack.as_bytes().get(name.len()), None | Some(b':' | b'\n'));
    if !null_proto && !(name.ends_with("Error") && starts) {
        return stack;
    }
    let mut len = name.len();
    let fallback = if null_proto {
        let f = null_proto_name(&stack);
        len = f.len();
        if f.is_empty() { "Error" } else { f }
    } else {
        "Error"
    };
    let mut prefix = class.prefix(fallback, "");
    prefix.pop();
    if name == prefix {
        return stack;
    }
    let rest = stack.get(len..).unwrap_or("");
    if prefix.contains(name) {
        if len == 0 {
            format!("{prefix}: {stack}")
        } else {
            format!("{prefix}{rest}")
        }
    } else {
        format!("{prefix} [{name}]{rest}")
    }
}

/// The class name a null-prototype error's stack starts with:
/// `/^([A-Z][a-z_ A-Z0-9[\]()-]+)(?::|\n {4}at)/` or
/// `/^([a-z_A-Z0-9-]*Error)$/`'s group, else empty.
fn null_proto_name(stack: &str) -> &str {
    let b = stack.as_bytes();
    let in_set = |c: u8| c.is_ascii_alphanumeric() || b"_ []()-".contains(&c);
    if b.first().is_some_and(u8::is_ascii_uppercase) {
        let end = 1 + b[1..].iter().take_while(|&&c| in_set(c)).count();
        if end > 1 {
            let rest = &stack[end..];
            let ok = rest.starts_with(':') || rest.starts_with("\n    at");
            if ok {
                return &stack[..end];
            }
        }
    }
    if stack.ends_with("Error")
        && b.iter()
            .all(|&c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
    {
        return stack;
    }
    ""
}

/// `identicalRange(a, b)`: the first run of more than three of `a`'s lines
/// that `b` also has in a row (with more than three lines from there on):
/// `(len, offset in a)`.
fn identical_range(a: &[String], b: &[&str]) -> Option<(usize, usize)> {
    for i in 0..a.len().saturating_sub(3) {
        let Some(pos) = b.iter().position(|l| *l == a[i]) else {
            continue;
        };
        let rest = b.len() - pos;
        if rest > 3 {
            let mut len = 1;
            let max = (a.len() - i).min(rest);
            while max > len && a[i + len] == b[pos + len] {
                len += 1;
            }
            if len > 3 {
                return Some((len, i));
            }
        }
    }
    None
}

fn more_items(n: usize) -> String {
    format!("... {n} more item{}", if n > 1 { "s" } else { "" })
}

/// Whether `k` is an array index key.
fn is_index(k: &str) -> bool {
    k.parse::<u32>()
        .is_ok_and(|n| n != u32::MAX && format!("{n}") == k)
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

/// `escapeKey`: control characters, `'`, `\` and C1 controls escaped.
fn escape_key(out: &mut String, s: &str) {
    for ch in s.chars() {
        let c = u32::from(ch);
        if c < 32 || c == 39 || c == 92 || (127..160).contains(&c) {
            push_meta(out, c as u16);
        } else {
            out.push(ch);
        }
    }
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
                out.push_str(&format!("\\u{c:x}"));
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
        _ => out.push_str(&format!("\\x{c:02X}")),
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
