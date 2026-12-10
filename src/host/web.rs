//! §4.3 Web platform globals — the WHATWG / WHATWG-adjacent browser globals a
//! script expects from a modern JS runtime, built on the §4.0 embedding API
//! ([`Interp::register_global_fn`] / [`Interp::register_global_constructor`] /
//! [`Ctx`]). Installed via [`install`].
//!
//! Implemented here: `TextEncoder` / `TextDecoder`, `atob` / `btoa`, `URL` /
//! `URLSearchParams`, `performance`, and a full-formatting `console`
//! (`structuredClone` is an engine global, `Interp`'s own full HTML
//! structured clone).
//!
//! Simplifications (deliberate, noted inline): URL host parsing does no IDNA /
//! punycode (hosts are stored roughly as given, ASCII-lowercased for special
//! schemes) and its path normalization covers the common `.`/`..` cases;
//! `url.searchParams` returns a fresh (non-live) `URLSearchParams`;
//! `TextDecoder` supports utf-8 / utf-16le / utf-16be.

use alloc::format;
use alloc::rc::Rc;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use core::cell::RefCell;
use std::collections::HashMap;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use crate::heap::Handle;
use crate::nanbox::{NanBox, Unpacked};
use crate::nbexec::{Ctx, Interp};

/// Install the §4.3 web-platform globals into `interp`.
pub fn install(interp: &mut Interp) {
    // `DOMException`.
    super::support::ensure_dom_exception(interp);
    install_encoding(interp);
    install_base64(interp);
    install_url(interp);
    install_performance(interp);
    install_console(interp);
    super::support::run_prelude(interp, "web_inspect", WEB_INSPECT_PRELUDE, &[]);
    // As Node's: the URL classes are non-enumerable globals with read-only,
    // non-enumerable prototypes.
    if let Some(g) = interp.global_object() {
        for name in ["URL", "URLSearchParams"] {
            let Some(ctor) = interp
                .realm()
                .get_property(g, name)
                .and_then(|v| v.as_handle())
                .map(Handle::from_raw)
            else {
                continue;
            };
            let realm = interp.realm_mut();
            realm.mark_hidden(ctor, "prototype");
            realm.set_readonly_property(ctor, "prototype");
            realm.mark_hidden(g, name);
        }
    }
}

/// Node's `util.inspect` hooks on `URL`, `URLSearchParams` and
/// `TextEncoder` (`inspect` is the function `util.inspect` passes its
/// custom inspectors).
const WEB_INSPECT_PRELUDE: &str = r#"
(function () {
  'use strict';
  var g = globalThis;
  var INSPECT = Symbol.for('nodejs.util.inspect.custom');
  function setInspector(ctor, method) {
    if (typeof ctor !== 'function') return;
    Object.defineProperty(ctor.prototype, INSPECT, { value: method, writable: true, configurable: true });
  }
  function nameOf(self) {
    var proto = Object.getPrototypeOf(self);
    return proto && typeof proto.constructor === 'function' ? proto.constructor.name : 'Object';
  }
  setInspector(g.URL, ({
    [INSPECT](depth, options) {
      var inspect = arguments[2];
      if (typeof depth === 'number' && depth < 0) return this;
      var u = this;
      var fields = {
        href: u.href, origin: u.origin, protocol: u.protocol, username: u.username,
        password: u.password, host: u.host, hostname: u.hostname, port: u.port,
        pathname: u.pathname, search: u.search, searchParams: u.searchParams, hash: u.hash
      };
      if (typeof inspect !== 'function') return nameOf(this);
      return nameOf(this) + ' ' + inspect(fields, Object.assign({}, options));
    }
  })[INSPECT]);
  var sgr = /\u001b\[[0-9;]*m/g;
  setInspector(g.URLSearchParams, ({
    [INSPECT](depth, options) {
      var inspect = arguments[2];
      if (typeof depth === 'number' && depth < 0) return options.stylize('[Object]', 'special');
      var name = this.constructor.name;
      if (typeof inspect !== 'function') return name;
      var inner = Object.assign({}, options);
      if (depth !== null) inner.depth = depth - 1;
      var out = [];
      this.forEach(function (v, k) { out.push(inspect(k, inner) + ' => ' + inspect(v, inner)); });
      var length = -2;
      for (var i = 0; i < out.length; i++) length += out[i].replace(sgr, '').length + 2;
      if (length > options.breakLength) return name + ' {\n  ' + out.join(',\n  ') + ' }';
      if (out.length) return name + ' { ' + out.join(', ') + ' }';
      return name + ' {}';
    }
  })[INSPECT]);
  setInspector(g.TextEncoder, ({
    [INSPECT](depth, options) {
      var inspect = arguments[2];
      // (Below depth 0, what Node's raw formatting prints for its encoders.)
      if (typeof depth === 'number' && depth < 0) return options.stylize('[' + nameOf(this) + ']', 'special');
      var fields = { encoding: this.encoding };
      return typeof inspect === 'function' ? inspect(fields, options) : nameOf(this);
    }
  })[INSPECT]);
})();
"#;

// ---------------------------------------------------------------------------
// small shared helpers
// ---------------------------------------------------------------------------

/// `args[i]` or `undefined`.
fn arg(args: &[NanBox], i: usize) -> NanBox {
    args.get(i).copied().unwrap_or_else(NanBox::undefined)
}

fn is_nullish(v: NanBox) -> bool {
    matches!(v.unpack(), Unpacked::Undefined | Unpacked::Null)
}

/// Read a named global (`globalThis[name]`), `undefined` on any failure.
fn global_get(cx: &mut Ctx, name: &str) -> NanBox {
    let g = cx.global();
    cx.get(g, name).unwrap_or_else(|_| NanBox::undefined())
}

/// Attach a host method (`register_fn`) to `target`'s own properties.
fn add_method<F>(interp: &mut Interp, target: NanBox, name: &str, length: u32, f: F)
where
    F: FnMut(&mut Ctx<'_>, NanBox, &[NanBox]) -> Result<NanBox, NanBox> + 'static,
{
    let m = interp.register_fn(name, length, f);
    if let Some(h) = target.as_handle().map(Handle::from_raw) {
        interp.realm_mut().set_property(h, name, m);
    }
}

/// The `.prototype` object of a constructor value, if any.
fn prototype_of(interp: &Interp, ctor: NanBox) -> Option<NanBox> {
    let h = ctor.as_handle().map(Handle::from_raw)?;
    interp.realm().get_property(h, "prototype")
}

/// Define a getter/setter accessor `name` on `proto`. `set` is a no-op-returning
/// closure for read-only accessors.
fn add_accessor<G, S>(interp: &mut Interp, proto: NanBox, name: &str, get: G, set: S)
where
    G: FnMut(&mut Ctx<'_>, NanBox, &[NanBox]) -> Result<NanBox, NanBox> + 'static,
    S: FnMut(&mut Ctx<'_>, NanBox, &[NanBox]) -> Result<NanBox, NanBox> + 'static,
{
    let g = interp.register_fn(&format!("get {name}"), 0, get);
    let s = interp.register_fn(&format!("set {name}"), 1, set);
    if let Some(h) = proto.as_handle().map(Handle::from_raw) {
        interp.realm_mut().define_accessor(h, name, g, s);
    }
}

/// A getter-only, enumerable accessor `name` on `proto` (a WebIDL
/// attribute).
fn add_getter<G>(interp: &mut Interp, proto: NanBox, name: &str, get: G)
where
    G: FnMut(&mut Ctx<'_>, NanBox, &[NanBox]) -> Result<NanBox, NanBox> + 'static,
{
    let g = interp.register_fn(&format!("get {name}"), 0, get);
    if let Some(h) = proto.as_handle().map(Handle::from_raw) {
        interp
            .realm_mut()
            .define_fresh_accessor(h, name, (g, NanBox::undefined()), true);
    }
}

/// Gives the global constructor `name` (`ctor`) a WebIDL interface's shape:
/// a non-enumerable global, a non-writable `prototype` and the prototype's
/// `@@toStringTag`.
fn webidl_class(interp: &mut Interp, name: &str, ctor: NanBox) {
    if let Some(g) = interp.global_object() {
        interp.realm_mut().mark_hidden(g, name);
    }
    if let Some(c) = ctor.as_handle().map(Handle::from_raw) {
        interp.realm_mut().mark_hidden(c, "prototype");
        interp.realm_mut().set_readonly_property(c, "prototype");
    }
    if let Some(p) = prototype_of(interp, ctor).and_then(|p| p.as_handle()) {
        let p = Handle::from_raw(p);
        let tag = interp.well_known_symbol("toStringTag");
        let v = interp.with_ctx(|cx| cx.string(name));
        interp.define_symbol_constant(p, tag, v);
    }
}

/// A hidden slot of `this`, if set.
fn hidden_slot(cx: &mut Ctx, this: NanBox, key: &str) -> Option<NanBox> {
    let h = this.as_handle().map(Handle::from_raw)?;
    cx.interp_mut().realm().get_property(h, key)
}

/// Build a JS value carrying an `InvalidCharacterError`-style name.
fn named_error(cx: &mut Ctx, name: &str, message: &str) -> NanBox {
    let e = cx.error(message);
    let n = cx.string(name);
    cx.set(e, "name", n);
    e
}

// ===========================================================================
// TextEncoder / TextDecoder
// ===========================================================================

fn install_encoding(interp: &mut Interp) {
    // --- TextEncoder ---
    let enc_ctor = interp.register_global_constructor("TextEncoder", 0, |cx, this, _args| {
        if let Some(h) = this.as_handle().map(Handle::from_raw) {
            cx.interp_mut()
                .realm_mut()
                .set_hidden_property(h, ENC_BRAND, NanBox::boolean(true));
        }
        Ok(this)
    });
    webidl_class(interp, "TextEncoder", enc_ctor);
    if let Some(proto) = prototype_of(interp, enc_ctor) {
        add_getter(interp, proto, "encoding", |cx, this, _args| {
            if hidden_slot(cx, this, ENC_BRAND).is_none() {
                return Err(invalid_this(cx, "TextEncoder"));
            }
            Ok(cx.string("utf-8"))
        });
        add_method(interp, proto, "encode", 0, |cx, _this, args| {
            let s = if is_nullish(arg(args, 0)) {
                String::new()
            } else {
                cx.to_string(arg(args, 0))?
            };
            Ok(cx.new_uint8_array(s.into_bytes()))
        });
        add_method(interp, proto, "encodeInto", 2, |cx, _this, args| {
            let src = cx.to_string(arg(args, 0))?;
            let dest = arg(args, 1);
            // Encoded straight into the destination's bytes.
            let counts = cx.with_bytes_mut(dest, |out| {
                let mut written = 0usize;
                let mut read = 0usize; // UTF-16 code units consumed
                for ch in src.chars() {
                    let n = ch.len_utf8();
                    if written + n > out.len() {
                        break;
                    }
                    ch.encode_utf8(&mut out[written..written + n]);
                    written += n;
                    read += ch.len_utf16();
                }
                (read, written)
            });
            let Some((read, written)) = counts else {
                return Err(
                    cx.type_error("The \"dest\" argument must be an instance of Uint8Array.")
                );
            };
            let out = cx.new_object();
            let r = NanBox::number(read as f64);
            let w = NanBox::number(written as f64);
            cx.set(out, "read", r);
            cx.set(out, "written", w);
            Ok(out)
        });
    }

    // --- TextDecoder ---
    let dec_ctor = interp.register_global_constructor("TextDecoder", 0, |cx, this, args| {
        let label = if is_nullish(arg(args, 0)) {
            String::from("utf-8")
        } else {
            cx.to_string(arg(args, 0))?
        };
        let Some(encoding) = normalize_encoding_label(&label) else {
            return Err(cx.range_error(&format!("The encoding label \"{label}\" is invalid.")));
        };
        let opts = arg(args, 1);
        let read_bool = |cx: &mut Ctx, key: &str| -> bool {
            if is_nullish(opts) {
                return false;
            }
            cx.get(opts, key).map(|v| cx.to_boolean(v)).unwrap_or(false)
        };
        let fatal = read_bool(cx, "fatal");
        let ignore_bom = read_bool(cx, "ignoreBOM");
        let enc_v = cx.string(encoding);
        if let Some(h) = this.as_handle().map(Handle::from_raw) {
            let realm = cx.interp_mut().realm_mut();
            realm.set_hidden_property(h, DEC_ENCODING, enc_v);
            realm.set_hidden_property(h, DEC_FATAL, NanBox::boolean(fatal));
            realm.set_hidden_property(h, DEC_IGNORE_BOM, NanBox::boolean(ignore_bom));
        }
        Ok(this)
    });
    webidl_class(interp, "TextDecoder", dec_ctor);
    if let Some(proto) = prototype_of(interp, dec_ctor) {
        for key in [DEC_ENCODING, DEC_FATAL, DEC_IGNORE_BOM] {
            let name = match key {
                DEC_ENCODING => "encoding",
                DEC_FATAL => "fatal",
                _ => "ignoreBOM",
            };
            add_getter(interp, proto, name, move |cx, this, _args| {
                hidden_slot(cx, this, key).ok_or_else(|| invalid_this(cx, "TextDecoder"))
            });
        }
        // `util.inspect` shows the attributes (they are not own properties):
        // as an object holding them, a `TextDecoder` (by its prototype chain)
        // that is shown plainly (its own inspect hook masked).
        let proto_slot = interp.persist(proto);
        let custom_key = {
            let sym = interp.symbol_for("nodejs.util.inspect.custom");
            interp.member_key(sym)
        };
        let key2 = custom_key.clone();
        let show = interp.register_fn("[nodejs.util.inspect.custom]", 2, move |cx, this, _a| {
            let proto = cx.persistent(proto_slot).as_handle().map(Handle::from_raw);
            let realm = cx.interp_mut().realm_mut();
            let shape = realm.new_object_with_proto(proto);
            realm.set_hidden_property(shape, &key2, NanBox::undefined());
            let out = realm.new_object_with_proto(Some(shape));
            for (key, name) in [
                (DEC_ENCODING, "encoding"),
                (DEC_FATAL, "fatal"),
                (DEC_IGNORE_BOM, "ignoreBOM"),
            ] {
                let v =
                    hidden_slot(cx, this, key).ok_or_else(|| invalid_this(cx, "TextDecoder"))?;
                cx.interp_mut().realm_mut().set_property(out, name, v);
            }
            Ok(NanBox::handle(out.to_raw()))
        });
        if let Some(p) = proto.as_handle().map(Handle::from_raw) {
            interp.realm_mut().set_hidden_property(p, &custom_key, show);
        }
        add_method(interp, proto, "decode", 0, |cx, this, args| {
            if hidden_slot(cx, this, DEC_ENCODING).is_none() {
                return Err(invalid_this(cx, "TextDecoder"));
            }
            let input = read_bytes(cx, arg(args, 0));
            let opts = arg(args, 1);
            let stream = !is_nullish(opts)
                && cx
                    .get(opts, "stream")
                    .map(|v| cx.to_boolean(v))
                    .unwrap_or(false);
            // `{ stream: true }`: the bytes of an incomplete trailing
            // character wait (as a hidden byte string) for the next call,
            // and the BOM is looked for only at the stream's start.
            let h = this.as_handle().map(Handle::from_raw);
            let hidden = |cx: &mut Ctx, key: &str| {
                h.and_then(|h| cx.interp_mut().realm().get_property(h, key))
                    .filter(|v| !v.is_undefined())
            };
            let mut bytes: Vec<u8> = match hidden(cx, DEC_PENDING) {
                Some(p) => cx.to_string(p)?.chars().map(|c| c as u8).collect(),
                None => Vec::new(),
            };
            bytes.extend_from_slice(&input);
            let started = hidden(cx, DEC_STARTED).is_some();
            let encoding = hidden_slot(cx, this, DEC_ENCODING)
                .and_then(|v| cx.to_string(v).ok())
                .unwrap_or_else(|| String::from("utf-8"));
            let fatal = hidden_slot(cx, this, DEC_FATAL).is_some_and(|v| cx.to_boolean(v));
            let ignore_bom =
                hidden_slot(cx, this, DEC_IGNORE_BOM).is_some_and(|v| cx.to_boolean(v));
            let keep = if stream {
                incomplete_tail(&bytes, &encoding)
            } else {
                0
            };
            let tail = bytes.split_off(bytes.len() - keep);
            if let Some(h) = h {
                let (pending, now_started) = if stream {
                    let s: String = tail.iter().map(|&b| char::from(b)).collect();
                    (cx.string(&s), NanBox::boolean(started || !bytes.is_empty()))
                } else {
                    (NanBox::undefined(), NanBox::undefined())
                };
                let realm = cx.interp_mut().realm_mut();
                realm.set_hidden_property(h, DEC_PENDING, pending);
                realm.set_hidden_property(h, DEC_STARTED, now_started);
            }
            match decode_bytes(&bytes, &encoding, fatal, ignore_bom || started) {
                Ok(s) => Ok(cx.string(&s)),
                Err(msg) => {
                    let e = cx.type_error(&msg);
                    let n = cx.string("TypeError");
                    cx.set(e, "name", n);
                    Err(e)
                }
            }
        });
    }
}

/// A streaming `TextDecoder`'s held-back bytes, and whether its stream has
/// started (past where a BOM could be).
const DEC_PENDING: &str = "\0decPending";
const DEC_STARTED: &str = "\0decStarted";
/// A `TextDecoder`'s `encoding` / `fatal` / `ignoreBOM`, and a
/// `TextEncoder`'s brand.
const DEC_ENCODING: &str = "\0decEncoding";
const DEC_FATAL: &str = "\0decFatal";
const DEC_IGNORE_BOM: &str = "\0decIgnoreBOM";
const ENC_BRAND: &str = "\0textEncoder";

/// Node's `ERR_INVALID_THIS` for a `class` method called on another object.
fn invalid_this(cx: &mut Ctx, class: &str) -> NanBox {
    let e = cx.type_error(&format!("Value of \"this\" must be of type {class}"));
    let c = cx.string("ERR_INVALID_THIS");
    cx.set(e, "code", c);
    e
}

/// How many trailing bytes of `bytes` are an incomplete character in
/// `encoding` (to hold back while streaming).
fn incomplete_tail(bytes: &[u8], encoding: &str) -> usize {
    if encoding == "utf-16le" || encoding == "utf-16be" {
        let odd = bytes.len() % 2;
        let whole = bytes.len() - odd;
        // (A lead surrogate waits for its trail.)
        if whole >= 2 {
            let (a, b) = (bytes[whole - 2], bytes[whole - 1]);
            let unit = if encoding == "utf-16be" {
                u16::from_be_bytes([a, b])
            } else {
                u16::from_le_bytes([a, b])
            };
            if (0xD800..0xDC00).contains(&unit) {
                return odd + 2;
            }
        }
        return odd;
    }
    // UTF-8: back over up to three continuation bytes to a lead byte.
    let n = bytes.len();
    for back in 1..=n.min(4) {
        let b = bytes[n - back];
        if b & 0xC0 == 0x80 {
            continue;
        }
        let need = match b {
            0xC2..=0xDF => 2,
            0xE0..=0xEF => 3,
            0xF0..=0xF4 => 4,
            _ => return 0,
        };
        return if back < need { back } else { 0 };
    }
    0
}

fn normalize_encoding_label(label: &str) -> Option<&'static str> {
    match label
        .trim_matches(|c: char| c.is_ascii_whitespace())
        .to_ascii_lowercase()
        .as_str()
    {
        "utf-8" | "utf8" | "unicode-1-1-utf-8" | "unicode11utf8" | "unicode20utf8"
        | "x-unicode20utf8" => Some("utf-8"),
        "utf-16le" | "utf-16" | "ucs-2" | "csunicode" | "unicode" | "unicodefeff"
        | "iso-10646-ucs-2" => Some("utf-16le"),
        "utf-16be" | "unicodefffe" => Some("utf-16be"),
        _ => None,
    }
}

fn decode_bytes(
    bytes: &[u8],
    encoding: &str,
    fatal: bool,
    ignore_bom: bool,
) -> Result<String, String> {
    match encoding {
        "utf-16le" | "utf-16be" => {
            let be = encoding == "utf-16be";
            let mut units: Vec<u16> = Vec::with_capacity(bytes.len() / 2);
            for pair in bytes.chunks(2) {
                if pair.len() < 2 {
                    if fatal {
                        return Err(String::from("The encoded data was not valid."));
                    }
                    break;
                }
                let u = if be {
                    u16::from_be_bytes([pair[0], pair[1]])
                } else {
                    u16::from_le_bytes([pair[0], pair[1]])
                };
                units.push(u);
            }
            let mut start = 0;
            if !ignore_bom && units.first() == Some(&0xFEFF) {
                start = 1;
            }
            if fatal {
                String::from_utf16(&units[start..])
                    .map_err(|_| String::from("The encoded data was not valid."))
            } else {
                Ok(String::from_utf16_lossy(&units[start..]))
            }
        }
        _ => {
            // utf-8
            let mut data = bytes;
            if !ignore_bom && data.starts_with(&[0xEF, 0xBB, 0xBF]) {
                data = &data[3..];
            }
            if fatal {
                core::str::from_utf8(data)
                    .map(ToString::to_string)
                    .map_err(|_| String::from("The encoded data was not valid."))
            } else {
                Ok(String::from_utf8_lossy(data).into_owned())
            }
        }
    }
}

/// Read the raw bytes of any BufferSource (ArrayBuffer / typed array /
/// DataView — the viewed window), straight from its store. Anything else is
/// converted with the `Uint8Array` constructor first (an array-like of
/// numbers); `null`/`undefined` read as no bytes.
fn read_bytes(cx: &mut Ctx, v: NanBox) -> Vec<u8> {
    if is_nullish(v) {
        return Vec::new();
    }
    if let Some(b) = cx.copy_bytes(v) {
        return b;
    }
    let u8ctor = global_get(cx, "Uint8Array");
    cx.construct(u8ctor, &[v])
        .ok()
        .and_then(|u| cx.copy_bytes(u))
        .unwrap_or_default()
}

// ===========================================================================
// atob / btoa
// ===========================================================================

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub(crate) fn b64_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0];
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        out.push(B64[(b0 >> 2) as usize] as char);
        out.push(B64[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(B64[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(B64[(b2 & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn b64_val(c: u8) -> Option<u8> {
    match c {
        b'A'..=b'Z' => Some(c - b'A'),
        b'a'..=b'z' => Some(c - b'a' + 26),
        b'0'..=b'9' => Some(c - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

fn b64_decode(input: &str) -> Result<Vec<u8>, ()> {
    // Strip ASCII whitespace (HTML "forgiving base64").
    let filtered: Vec<u8> = input
        .bytes()
        .filter(|b| !matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0c))
        .collect();
    let mut data = &filtered[..];
    // Drop up to two trailing '='.
    let mut pad = 0;
    while pad < 2 && data.last() == Some(&b'=') {
        data = &data[..data.len() - 1];
        pad += 1;
    }
    if data.contains(&b'=') {
        return Err(());
    }
    if data.len() % 4 == 1 {
        return Err(());
    }
    let mut vals = Vec::with_capacity(data.len());
    for &b in data {
        vals.push(b64_val(b).ok_or(())?);
    }
    let mut out = Vec::with_capacity(vals.len() * 3 / 4);
    for chunk in vals.chunks(4) {
        match chunk.len() {
            4 => {
                out.push((chunk[0] << 2) | (chunk[1] >> 4));
                out.push((chunk[1] << 4) | (chunk[2] >> 2));
                out.push((chunk[2] << 6) | chunk[3]);
            }
            3 => {
                out.push((chunk[0] << 2) | (chunk[1] >> 4));
                out.push((chunk[1] << 4) | (chunk[2] >> 2));
            }
            2 => {
                out.push((chunk[0] << 2) | (chunk[1] >> 4));
            }
            _ => return Err(()),
        }
    }
    Ok(out)
}

fn install_base64(interp: &mut Interp) {
    interp.register_global_fn("btoa", 1, |cx, _this, args| {
        let s = cx.to_string(arg(args, 0))?;
        let mut bytes = Vec::with_capacity(s.len());
        for ch in s.chars() {
            let code = ch as u32;
            if code > 0xFF {
                return Err(named_error(
                    cx,
                    "InvalidCharacterError",
                    "The string to be encoded contains characters outside of the Latin1 range.",
                ));
            }
            bytes.push(code as u8);
        }
        let out = b64_encode(&bytes);
        Ok(cx.string(&out))
    });

    interp.register_global_fn("atob", 1, |cx, _this, args| {
        let s = cx.to_string(arg(args, 0))?;
        match b64_decode(&s) {
            Ok(bytes) => {
                let out: String = bytes.iter().map(|&b| char::from(b)).collect();
                Ok(cx.string(&out))
            }
            Err(()) => Err(named_error(
                cx,
                "InvalidCharacterError",
                "The string to be decoded is not correctly encoded.",
            )),
        }
    });
    // (Enumerable globals, as Node's.)
    if let Some(g) = interp.global_object() {
        interp.realm_mut().clear_hidden_property(g, "atob");
        interp.realm_mut().clear_hidden_property(g, "btoa");
    }
}

// ===========================================================================
// URL / URLSearchParams
// ===========================================================================

#[derive(Clone, Default)]
struct UrlState {
    scheme: String,
    username: String,
    password: String,
    host: String,
    port: String,
    path: String,
    query: Option<String>,
    fragment: Option<String>,
    special: bool,
    has_authority: bool,
}

fn is_special(scheme: &str) -> bool {
    matches!(scheme, "http" | "https" | "ws" | "wss" | "ftp" | "file")
}

fn default_port(scheme: &str) -> Option<&'static str> {
    match scheme {
        "http" | "ws" => Some("80"),
        "https" | "wss" => Some("443"),
        "ftp" => Some("21"),
        _ => None,
    }
}

impl UrlState {
    fn href(&self) -> String {
        let mut s = format!("{}:", self.scheme);
        if self.has_authority {
            s.push_str("//");
            if !self.username.is_empty() || !self.password.is_empty() {
                s.push_str(&self.username);
                if !self.password.is_empty() {
                    s.push(':');
                    s.push_str(&self.password);
                }
                s.push('@');
            }
            s.push_str(&self.host);
            if !self.port.is_empty() {
                s.push(':');
                s.push_str(&self.port);
            }
        }
        s.push_str(&self.path);
        if let Some(q) = &self.query {
            s.push('?');
            s.push_str(q);
        }
        if let Some(f) = &self.fragment {
            s.push('#');
            s.push_str(f);
        }
        s
    }

    fn host_str(&self) -> String {
        if self.port.is_empty() {
            self.host.clone()
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    fn origin(&self) -> String {
        if self.special && self.scheme != "file" && !self.host.is_empty() {
            let mut s = format!("{}://{}", self.scheme, self.host);
            if !self.port.is_empty() {
                s.push(':');
                s.push_str(&self.port);
            }
            s
        } else {
            String::from("null")
        }
    }
}

/// Split a `path[?query][#fragment]` tail.
fn split_pqf(s: &str) -> (String, Option<String>, Option<String>) {
    let (before_frag, frag) = match s.find('#') {
        Some(i) => (&s[..i], Some(s[i + 1..].to_string())),
        None => (s, None),
    };
    let (path, query) = match before_frag.find('?') {
        Some(i) => (&before_frag[..i], Some(before_frag[i + 1..].to_string())),
        None => (before_frag, None),
    };
    (path.to_string(), query, frag)
}

/// Collapse `.`/`..` segments, preserving leading and trailing slashes.
fn normalize_path(path: &str) -> String {
    if path.is_empty() {
        return String::new();
    }
    let absolute = path.starts_with('/');
    let segs: Vec<&str> = path.split('/').collect();
    let mut out: Vec<&str> = Vec::new();
    let last = segs.len() - 1;
    for (i, seg) in segs.iter().enumerate() {
        match *seg {
            "." => {
                if i == last {
                    out.push("");
                }
            }
            ".." => {
                if !out.is_empty() && !out.last().unwrap().is_empty() {
                    out.pop();
                } else if out.is_empty() && !absolute {
                    out.push("..");
                }
                if i == last {
                    out.push("");
                }
            }
            "" => {
                // Trailing slash (or leading empty from an absolute prefix, which
                // the `absolute` prefix below re-adds). Interior `//` collapses.
                if i == last && i != 0 {
                    out.push("");
                }
            }
            other => out.push(other),
        }
    }
    let joined = out.join("/");
    if absolute {
        format!("/{}", joined.trim_start_matches('/'))
    } else {
        joined
    }
}

fn parse_host_port(hp: &str, st: &mut UrlState) {
    if let Some(rest) = hp.strip_prefix('[') {
        // IPv6 literal — keep brackets, no normalization.
        if let Some(end) = rest.find(']') {
            st.host = format!("[{}]", &rest[..end]);
            let tail = &rest[end + 1..];
            if let Some(p) = tail.strip_prefix(':') {
                set_port(p, st);
            }
        } else {
            st.host = format!("[{rest}");
        }
        return;
    }
    match hp.rfind(':') {
        Some(i) => {
            st.host = normalize_host(&hp[..i], st.special);
            set_port(&hp[i + 1..], st);
        }
        None => st.host = normalize_host(hp, st.special),
    }
}

fn normalize_host(h: &str, special: bool) -> String {
    if special {
        h.to_ascii_lowercase()
    } else {
        h.to_string()
    }
}

fn set_port(p: &str, st: &mut UrlState) {
    if p.is_empty() {
        st.port = String::new();
        return;
    }
    // Keep only if all digits; drop a default port.
    if p.bytes().all(|b| b.is_ascii_digit()) {
        // Normalize leading zeros (spec parses as integer).
        let n: u64 = p.parse().unwrap_or(0);
        let norm = n.to_string();
        if default_port(&st.scheme) == Some(norm.as_str()) {
            st.port = String::new();
        } else {
            st.port = norm;
        }
    }
}

fn parse_authority_and_path(s: &str, st: &mut UrlState) {
    let end = s
        .find(|c| c == '/' || c == '?' || c == '#' || (st.special && c == '\\'))
        .unwrap_or(s.len());
    let authority = &s[..end];
    let remainder = &s[end..];
    let (userinfo, hostport) = match authority.rfind('@') {
        Some(i) => (Some(&authority[..i]), &authority[i + 1..]),
        None => (None, authority),
    };
    if let Some(ui) = userinfo {
        match ui.find(':') {
            Some(j) => {
                st.username = ui[..j].to_string();
                st.password = ui[j + 1..].to_string();
            }
            None => st.username = ui.to_string(),
        }
    }
    parse_host_port(hostport, st);
    let normalized_remainder: String = remainder.replace('\\', "/");
    let src = if st.special {
        normalized_remainder.as_str()
    } else {
        remainder
    };
    let (p, q, f) = split_pqf(src);
    st.path = if p.is_empty() {
        if st.special {
            String::from("/")
        } else {
            String::new()
        }
    } else {
        normalize_path(&p)
    };
    st.query = q;
    st.fragment = f;
}

/// Parse `input`, resolving against `base` when it is not absolute.
fn parse_url(input: &str, base: Option<&UrlState>) -> Result<UrlState, String> {
    let trimmed = input.trim_matches(|c: char| c <= ' ');
    let cleaned: String = trimmed
        .chars()
        .filter(|&c| c != '\t' && c != '\n' && c != '\r')
        .collect();

    if let Some(st) = parse_absolute(&cleaned) {
        return Ok(st);
    }
    if let Some(base) = base {
        return resolve_relative(&cleaned, base);
    }
    Err(format!("Invalid URL: {input}"))
}

fn parse_absolute(input: &str) -> Option<UrlState> {
    let colon = input.find(':')?;
    let scheme = &input[..colon];
    if scheme.is_empty() || !scheme.as_bytes()[0].is_ascii_alphabetic() {
        return None;
    }
    if !scheme
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
    {
        return None;
    }
    let scheme = scheme.to_ascii_lowercase();
    let special = is_special(&scheme);
    let rest = &input[colon + 1..];
    let mut st = UrlState {
        scheme,
        special,
        ..UrlState::default()
    };
    if st.scheme == "file" {
        // `file:///p` and `file:/p` have an empty host; `file://h/p` names
        // host `h`.
        st.has_authority = true;
        let r = rest.replace('\\', "/");
        match r.strip_prefix("//") {
            Some(after) => parse_authority_and_path(after, &mut st),
            None => {
                parse_authority_and_path(&alloc::format!("/{}", r.trim_start_matches('/')), &mut st)
            }
        }
    } else if special {
        let after = rest.trim_start_matches(['/', '\\']);
        st.has_authority = true;
        parse_authority_and_path(after, &mut st);
    } else if let Some(after) = rest.strip_prefix("//") {
        st.has_authority = true;
        parse_authority_and_path(after, &mut st);
    } else {
        // Opaque path (e.g. `mailto:`, `data:`).
        let (p, q, f) = split_pqf(rest);
        st.path = p;
        st.query = q;
        st.fragment = f;
    }
    Some(st)
}

fn resolve_relative(input: &str, base: &UrlState) -> Result<UrlState, String> {
    let mut st = base.clone();
    if input.is_empty() {
        st.fragment = None;
        return Ok(st);
    }
    let first = input.as_bytes()[0];
    match first {
        b'#' => {
            st.fragment = Some(input[1..].to_string());
            Ok(st)
        }
        b'?' => {
            st.query = Some(input[1..].to_string());
            st.fragment = None;
            Ok(st)
        }
        _ if input.starts_with("//") && base.special => {
            // protocol-relative
            let mut new = UrlState {
                scheme: base.scheme.clone(),
                special: base.special,
                has_authority: true,
                ..UrlState::default()
            };
            parse_authority_and_path(&input[2..], &mut new);
            Ok(new)
        }
        b'/' => {
            let (p, q, f) = split_pqf(input);
            st.path = normalize_path(&p);
            st.query = q;
            st.fragment = f;
            Ok(st)
        }
        b'\\' if base.special => {
            let repl = input.replace('\\', "/");
            let (p, q, f) = split_pqf(&repl);
            st.path = normalize_path(&p);
            st.query = q;
            st.fragment = f;
            Ok(st)
        }
        _ => {
            let (p, q, f) = split_pqf(input);
            let base_dir = match base.path.rfind('/') {
                Some(i) => &base.path[..=i],
                None => "/",
            };
            let merged = format!("{base_dir}{p}");
            st.path = normalize_path(&merged);
            st.query = q;
            st.fragment = f;
            Ok(st)
        }
    }
}

// --- URLSearchParams application/x-www-form-urlencoded helpers ---

fn form_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hi = (bytes[i + 1] as char).to_digit(16);
                let lo = (bytes[i + 2] as char).to_digit(16);
                if let (Some(hi), Some(lo)) = (hi, lo) {
                    out.push((hi * 16 + lo) as u8);
                    i += 3;
                } else {
                    out.push(bytes[i]);
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn form_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b' ' => out.push('+'),
            b'*' | b'-' | b'.' | b'_' => out.push(b as char),
            b if b.is_ascii_alphanumeric() => out.push(b as char),
            b => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn parse_query_pairs(s: &str) -> Vec<(String, String)> {
    let s = s.strip_prefix('?').unwrap_or(s);
    if s.is_empty() {
        return Vec::new();
    }
    s.split('&')
        .filter(|p| !p.is_empty())
        .map(|p| match p.find('=') {
            Some(i) => (form_decode(&p[..i]), form_decode(&p[i + 1..])),
            None => (form_decode(p), String::new()),
        })
        .collect()
}

fn serialize_pairs(pairs: &[(String, String)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", form_encode(k), form_encode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

/// Build an array iterator (a proper iterator object) over `items`.
fn array_iterator(cx: &mut Ctx, iter_key: &str, items: Vec<NanBox>) -> Result<NanBox, NanBox> {
    let arr = cx.new_array(items);
    let itfn = cx.get(arr, iter_key)?;
    cx.call(itfn, arr, &[])
}

fn usp_pairs(cx: &Ctx, this: NanBox) -> Vec<(String, String)> {
    cx.native_state::<Vec<(String, String)>>(this)
        .cloned()
        .unwrap_or_default()
}

fn install_url(interp: &mut Interp) {
    // Precompute the Symbol.iterator storage key so search-params can hand back
    // genuine iterators.
    let iter_sym = interp.well_known_symbol("iterator");
    let iter_key = interp.member_key(iter_sym);

    // --- URLSearchParams ---
    let usp_ctor = interp.register_global_constructor("URLSearchParams", 0, |cx, this, args| {
        let init = arg(args, 0);
        let pairs: Vec<(String, String)> = if is_nullish(init) {
            Vec::new()
        } else if let Some(existing) = cx.native_state::<Vec<(String, String)>>(init) {
            existing.clone()
        } else if cx.is_array(init) {
            let n = cx.array_len(init).unwrap_or(0);
            let mut out = Vec::with_capacity(n);
            for i in 0..n {
                let pair = cx.array_get(init, i);
                let k = cx.array_get(pair, 0);
                let v = cx.array_get(pair, 1);
                out.push((cx.to_string(k)?, cx.to_string(v)?));
            }
            out
        } else if cx.type_of(init) == "object" {
            let keys = cx.own_keys(init);
            let mut out = Vec::with_capacity(keys.len());
            for k in keys {
                let v = cx.get(init, &k)?;
                out.push((k, cx.to_string(v)?));
            }
            out
        } else {
            parse_query_pairs(&cx.to_string(init)?)
        };
        cx.set_native_state(this, pairs);
        Ok(this)
    });

    if let Some(proto) = prototype_of(interp, usp_ctor) {
        add_method(interp, proto, "get", 1, |cx, this, args| {
            let key = cx.to_string(arg(args, 0))?;
            let pairs = usp_pairs(cx, this);
            match pairs.iter().find(|(k, _)| *k == key) {
                Some((_, v)) => Ok(cx.string(v)),
                None => Ok(NanBox::null()),
            }
        });
        add_method(interp, proto, "getAll", 1, |cx, this, args| {
            let key = cx.to_string(arg(args, 0))?;
            let pairs = usp_pairs(cx, this);
            let vals: Vec<NanBox> = pairs
                .iter()
                .filter(|(k, _)| *k == key)
                .map(|(_, v)| cx.string(v))
                .collect();
            Ok(cx.new_array(vals))
        });
        add_method(interp, proto, "has", 1, |cx, this, args| {
            let key = cx.to_string(arg(args, 0))?;
            let has_val = !is_nullish(arg(args, 1));
            let val = if has_val {
                Some(cx.to_string(arg(args, 1))?)
            } else {
                None
            };
            let pairs = usp_pairs(cx, this);
            let found = pairs
                .iter()
                .any(|(k, v)| *k == key && val.as_ref().map(|vv| vv == v).unwrap_or(true));
            Ok(NanBox::boolean(found))
        });
        add_method(interp, proto, "append", 2, |cx, this, args| {
            let k = cx.to_string(arg(args, 0))?;
            let v = cx.to_string(arg(args, 1))?;
            let mut pairs = usp_pairs(cx, this);
            pairs.push((k, v));
            cx.set_native_state(this, pairs);
            Ok(NanBox::undefined())
        });
        add_method(interp, proto, "set", 2, |cx, this, args| {
            let k = cx.to_string(arg(args, 0))?;
            let v = cx.to_string(arg(args, 1))?;
            let mut pairs = usp_pairs(cx, this);
            if let Some(pos) = pairs.iter().position(|(kk, _)| *kk == k) {
                pairs[pos].1 = v;
                // Keep the (now-updated) first occurrence; drop later duplicates.
                let mut seen = false;
                pairs.retain(|(kk, _)| {
                    if *kk == k {
                        if seen {
                            false
                        } else {
                            seen = true;
                            true
                        }
                    } else {
                        true
                    }
                });
            } else {
                pairs.push((k, v));
            }
            cx.set_native_state(this, pairs);
            Ok(NanBox::undefined())
        });
        add_method(interp, proto, "delete", 1, |cx, this, args| {
            let k = cx.to_string(arg(args, 0))?;
            let has_val = !is_nullish(arg(args, 1));
            let val = if has_val {
                Some(cx.to_string(arg(args, 1))?)
            } else {
                None
            };
            let mut pairs = usp_pairs(cx, this);
            pairs.retain(|(kk, vv)| !(*kk == k && val.as_ref().map(|v| v == vv).unwrap_or(true)));
            cx.set_native_state(this, pairs);
            Ok(NanBox::undefined())
        });
        add_method(interp, proto, "sort", 0, |cx, this, _args| {
            let mut pairs = usp_pairs(cx, this);
            pairs.sort_by(|a, b| a.0.cmp(&b.0));
            cx.set_native_state(this, pairs);
            Ok(NanBox::undefined())
        });
        add_method(interp, proto, "toString", 0, |cx, this, _args| {
            let pairs = usp_pairs(cx, this);
            Ok(cx.string(&serialize_pairs(&pairs)))
        });
        add_method(interp, proto, "forEach", 1, |cx, this, args| {
            let cb = arg(args, 0);
            let this_arg = arg(args, 1);
            let pairs = usp_pairs(cx, this);
            for (k, v) in pairs {
                let kv = cx.string(&k);
                let vv = cx.string(&v);
                cx.call(cb, this_arg, &[vv, kv, this])?;
            }
            Ok(NanBox::undefined())
        });

        // entries / keys / values return genuine iterators.
        let ik = iter_key.clone();
        add_method(interp, proto, "entries", 0, move |cx, this, _args| {
            let pairs = usp_pairs(cx, this);
            let items: Vec<NanBox> = pairs
                .iter()
                .map(|(k, v)| {
                    let kv = cx.string(k);
                    let vv = cx.string(v);
                    cx.new_array(vec![kv, vv])
                })
                .collect();
            array_iterator(cx, &ik, items)
        });
        let ik = iter_key.clone();
        add_method(interp, proto, "keys", 0, move |cx, this, _args| {
            let pairs = usp_pairs(cx, this);
            let items: Vec<NanBox> = pairs.iter().map(|(k, _)| cx.string(k)).collect();
            array_iterator(cx, &ik, items)
        });
        let ik = iter_key.clone();
        add_method(interp, proto, "values", 0, move |cx, this, _args| {
            let pairs = usp_pairs(cx, this);
            let items: Vec<NanBox> = pairs.iter().map(|(_, v)| cx.string(v)).collect();
            array_iterator(cx, &ik, items)
        });

        // [Symbol.iterator] === entries
        let ik = iter_key.clone();
        let sym_iter = interp.register_fn("[Symbol.iterator]", 0, move |cx, this, _args| {
            let pairs = usp_pairs(cx, this);
            let items: Vec<NanBox> = pairs
                .iter()
                .map(|(k, v)| {
                    let kv = cx.string(k);
                    let vv = cx.string(v);
                    cx.new_array(vec![kv, vv])
                })
                .collect();
            array_iterator(cx, &ik, items)
        });
        if let Some(ph) = proto.as_handle().map(Handle::from_raw) {
            interp.realm_mut().set_property(ph, &iter_key, sym_iter);
        }
    }

    // --- URL ---
    let url_ctor = interp.register_global_constructor("URL", 1, |cx, this, args| {
        let url = cx.to_string(arg(args, 0))?;
        let base_arg = arg(args, 1);
        let base_state = if is_nullish(base_arg) {
            None
        } else {
            let bs = cx.to_string(base_arg)?;
            match parse_url(&bs, None) {
                Ok(s) => Some(s),
                Err(_) => return Err(cx.type_error(&format!("Invalid base URL: {bs}"))),
            }
        };
        match parse_url(&url, base_state.as_ref()) {
            Ok(st) => {
                cx.set_native_state(this, st);
                Ok(this)
            }
            Err(msg) => Err(cx.type_error(&msg)),
        }
    });

    if let Some(proto) = prototype_of(interp, url_ctor) {
        url_accessor(interp, proto, "href", UrlState::href, |st, v| {
            if let Ok(new) = parse_url(v, None) {
                *st = new;
            }
        });
        url_accessor(
            interp,
            proto,
            "protocol",
            |st| format!("{}:", st.scheme),
            |st, v| {
                let s = v.trim_end_matches(':').to_ascii_lowercase();
                if !s.is_empty() {
                    st.special = is_special(&s);
                    st.scheme = s;
                }
            },
        );
        url_accessor(
            interp,
            proto,
            "hostname",
            |st| st.host.clone(),
            |st, v| st.host = normalize_host(v, st.special),
        );
        url_accessor(interp, proto, "host", UrlState::host_str, |st, v| {
            parse_host_port(v, st);
        });
        url_accessor(
            interp,
            proto,
            "port",
            |st| st.port.clone(),
            |st, v| set_port(v, st),
        );
        url_accessor(
            interp,
            proto,
            "pathname",
            |st| st.path.clone(),
            |st, v| {
                st.path = if st.has_authority && !v.starts_with('/') && !v.is_empty() {
                    format!("/{v}")
                } else {
                    v.to_string()
                };
            },
        );
        url_accessor(
            interp,
            proto,
            "search",
            |st| match &st.query {
                Some(q) if !q.is_empty() => format!("?{q}"),
                _ => String::new(),
            },
            |st, v| {
                let v = v.strip_prefix('?').unwrap_or(v);
                st.query = if v.is_empty() {
                    None
                } else {
                    Some(v.to_string())
                };
            },
        );
        url_accessor(
            interp,
            proto,
            "hash",
            |st| match &st.fragment {
                Some(f) if !f.is_empty() => format!("#{f}"),
                _ => String::new(),
            },
            |st, v| {
                let v = v.strip_prefix('#').unwrap_or(v);
                st.fragment = if v.is_empty() {
                    None
                } else {
                    Some(v.to_string())
                };
            },
        );
        url_accessor(
            interp,
            proto,
            "username",
            |st| st.username.clone(),
            |st, v| st.username = v.to_string(),
        );
        url_accessor(
            interp,
            proto,
            "password",
            |st| st.password.clone(),
            |st, v| st.password = v.to_string(),
        );

        // origin — read-only.
        add_accessor(
            interp,
            proto,
            "origin",
            |cx, this, _args| {
                let s = cx
                    .native_state::<UrlState>(this)
                    .map(UrlState::origin)
                    .unwrap_or_default();
                Ok(cx.string(&s))
            },
            |_cx, _this, _args| Ok(NanBox::undefined()),
        );

        // searchParams — read-only, returns a fresh (non-live) URLSearchParams.
        add_accessor(
            interp,
            proto,
            "searchParams",
            |cx, this, _args| {
                let q = cx
                    .native_state::<UrlState>(this)
                    .and_then(|st| st.query.clone())
                    .unwrap_or_default();
                let ctor = global_get(cx, "URLSearchParams");
                let qs = cx.string(&q);
                cx.construct(ctor, &[qs])
            },
            |_cx, _this, _args| Ok(NanBox::undefined()),
        );

        add_method(interp, proto, "toString", 0, |cx, this, _args| {
            let s = cx
                .native_state::<UrlState>(this)
                .map(UrlState::href)
                .unwrap_or_default();
            Ok(cx.string(&s))
        });
        add_method(interp, proto, "toJSON", 0, |cx, this, _args| {
            let s = cx
                .native_state::<UrlState>(this)
                .map(UrlState::href)
                .unwrap_or_default();
            Ok(cx.string(&s))
        });
    }
}

/// Install a `name` getter/setter on the URL prototype backed by `get`/`set`
/// over the instance's [`UrlState`].
fn url_accessor(
    interp: &mut Interp,
    proto: NanBox,
    name: &str,
    get: fn(&UrlState) -> String,
    set: fn(&mut UrlState, &str),
) {
    add_accessor(
        interp,
        proto,
        name,
        move |cx, this, _args| {
            let s = cx
                .native_state::<UrlState>(this)
                .map(get)
                .unwrap_or_default();
            Ok(cx.string(&s))
        },
        move |cx, this, args| {
            let v = cx.to_string(arg(args, 0))?;
            let mut st = cx
                .native_state::<UrlState>(this)
                .cloned()
                .unwrap_or_default();
            set(&mut st, &v);
            cx.set_native_state(this, st);
            Ok(NanBox::undefined())
        },
    );
}

// ===========================================================================
// performance
// ===========================================================================

struct PerfEntry {
    name: String,
    entry_type: &'static str,
    start_time: f64,
    duration: f64,
}

#[derive(Default)]
struct PerfState {
    entries: Vec<PerfEntry>,
}

/// `performance.mark` / `measure` (`method`) as `node:perf_hooks` makes
/// them, returning a `PerformanceMark` / `PerformanceMeasure`: the first call
/// loads the module (by reading the global `PerformanceMark`, a deferred
/// trigger), which upgrades `performance` in place, removing these own
/// methods, and the call goes to its prototype's. `None` where the module
/// does not load (this build or embedder has no `perf_hooks`): the call is
/// this file's own.
fn via_perf_hooks(
    cx: &mut Ctx<'_>,
    perf_slot: u32,
    method: &str,
    args: &[NanBox],
) -> Option<Result<NanBox, NanBox>> {
    let perf = cx.persistent(perf_slot);
    let g = cx.global();
    if let Err(e) = cx.holding(args, |cx| cx.get(g, "PerformanceMark")) {
        return Some(Err(e));
    }
    if cx.has_own(perf, method) {
        return None;
    }
    let f = match cx.get(perf, method) {
        Ok(f) if cx.is_callable(f) => f,
        Ok(_) => return None,
        Err(e) => return Some(Err(e)),
    };
    Some(cx.call(f, perf, args))
}

fn install_performance(interp: &mut Interp) {
    let start = Instant::now();
    let time_origin = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64() * 1000.0)
        .unwrap_or(0.0);
    let state = Rc::new(RefCell::new(PerfState::default()));

    let perf = {
        let h = interp.realm_mut().new_object();
        NanBox::handle(h.to_raw())
    };

    // now()
    let start_now = start;
    add_method(interp, perf, "now", 0, move |cx, _this, _args| {
        let ms = start_now.elapsed().as_secs_f64() * 1000.0;
        Ok(cx.number(ms))
    });

    // timeOrigin (data property)
    if let Some(ph) = perf.as_handle().map(Handle::from_raw) {
        interp
            .realm_mut()
            .set_property(ph, "timeOrigin", NanBox::number(time_origin));
    }

    // mark(name)
    let st = state.clone();
    let mark_start = start;
    let perf_slot = interp.persist(perf);
    add_method(interp, perf, "mark", 1, move |cx, _this, args| {
        if let Some(r) = via_perf_hooks(cx, perf_slot, "mark", args) {
            return r;
        }
        let name = cx.to_string(arg(args, 0))?;
        let start_time = mark_start.elapsed().as_secs_f64() * 1000.0;
        st.borrow_mut().entries.push(PerfEntry {
            name: name.clone(),
            entry_type: "mark",
            start_time,
            duration: 0.0,
        });
        Ok(perf_entry_object(cx, &name, "mark", start_time, 0.0))
    });

    // measure(name, startMark?, endMark?)
    let st = state.clone();
    let measure_start = start;
    add_method(interp, perf, "measure", 1, move |cx, _this, args| {
        if let Some(r) = via_perf_hooks(cx, perf_slot, "measure", args) {
            return r;
        }
        let name = cx.to_string(arg(args, 0))?;
        let now = measure_start.elapsed().as_secs_f64() * 1000.0;
        let resolve_mark = |cx: &mut Ctx, v: NanBox, fallback: f64| -> f64 {
            if is_nullish(v) {
                return fallback;
            }
            if cx.type_of(v) == "number" {
                return cx.to_number(v).unwrap_or(fallback);
            }
            let name = cx.to_string(v).unwrap_or_default();
            st.borrow()
                .entries
                .iter()
                .rev()
                .find(|e| e.name == name)
                .map(|e| e.start_time)
                .unwrap_or(fallback)
        };
        let start_time = resolve_mark(cx, arg(args, 1), 0.0);
        let end_time = resolve_mark(cx, arg(args, 2), now);
        let duration = end_time - start_time;
        st.borrow_mut().entries.push(PerfEntry {
            name: name.clone(),
            entry_type: "measure",
            start_time,
            duration,
        });
        Ok(perf_entry_object(
            cx, &name, "measure", start_time, duration,
        ))
    });

    // getEntriesByName(name, type?)
    let st = state.clone();
    add_method(
        interp,
        perf,
        "getEntriesByName",
        1,
        move |cx, _this, args| {
            let name = cx.to_string(arg(args, 0))?;
            let ty = if is_nullish(arg(args, 1)) {
                None
            } else {
                Some(cx.to_string(arg(args, 1))?)
            };
            let matched: Vec<(String, &'static str, f64, f64)> = st
                .borrow()
                .entries
                .iter()
                .filter(|e| {
                    e.name == name && ty.as_ref().map(|t| t == e.entry_type).unwrap_or(true)
                })
                .map(|e| (e.name.clone(), e.entry_type, e.start_time, e.duration))
                .collect();
            let objs: Vec<NanBox> = matched
                .into_iter()
                .map(|(n, t, s, d)| perf_entry_object(cx, &n, t, s, d))
                .collect();
            Ok(cx.new_array(objs))
        },
    );

    // getEntriesByType(type)
    let st = state.clone();
    add_method(
        interp,
        perf,
        "getEntriesByType",
        1,
        move |cx, _this, args| {
            let ty = cx.to_string(arg(args, 0))?;
            let matched: Vec<(String, &'static str, f64, f64)> = st
                .borrow()
                .entries
                .iter()
                .filter(|e| e.entry_type == ty)
                .map(|e| (e.name.clone(), e.entry_type, e.start_time, e.duration))
                .collect();
            let objs: Vec<NanBox> = matched
                .into_iter()
                .map(|(n, t, s, d)| perf_entry_object(cx, &n, t, s, d))
                .collect();
            Ok(cx.new_array(objs))
        },
    );

    // clearMarks(name?)
    let st = state.clone();
    add_method(interp, perf, "clearMarks", 0, move |cx, _this, args| {
        let name = if is_nullish(arg(args, 0)) {
            None
        } else {
            Some(cx.to_string(arg(args, 0))?)
        };
        st.borrow_mut().entries.retain(|e| {
            e.entry_type != "mark" || name.as_ref().map(|n| n != &e.name).unwrap_or(false)
        });
        Ok(NanBox::undefined())
    });

    // clearMeasures(name?)
    let st = state.clone();
    add_method(interp, perf, "clearMeasures", 0, move |cx, _this, args| {
        let name = if is_nullish(arg(args, 0)) {
            None
        } else {
            Some(cx.to_string(arg(args, 0))?)
        };
        st.borrow_mut().entries.retain(|e| {
            e.entry_type != "measure" || name.as_ref().map(|n| n != &e.name).unwrap_or(false)
        });
        Ok(NanBox::undefined())
    });

    interp.declare_global("performance", perf);
}

fn perf_entry_object(
    cx: &mut Ctx,
    name: &str,
    entry_type: &str,
    start_time: f64,
    duration: f64,
) -> NanBox {
    let o = cx.new_object();
    let n = cx.string(name);
    cx.set(o, "name", n);
    let t = cx.string(entry_type);
    cx.set(o, "entryType", t);
    cx.set(o, "startTime", NanBox::number(start_time));
    cx.set(o, "duration", NanBox::number(duration));
    o
}

// ===========================================================================
// console
// ===========================================================================

#[derive(Default)]
struct ConsoleState {
    indent: usize,
    counts: HashMap<String, u64>,
    timers: HashMap<String, Instant>,
}

fn install_console(interp: &mut Interp) {
    // Capture the engine's native `console.log` so our formatting still lands in
    // `interp.output()`. Persist it so it survives across calls and GC.
    let native_log = interp
        .global_object()
        .and_then(|g| interp.realm().get_property(g, "console"))
        .and_then(|c| c.as_handle().map(Handle::from_raw))
        .and_then(|ch| interp.realm().get_property(ch, "log"))
        .unwrap_or_else(NanBox::undefined);
    let log_idx = interp.persist(native_log);

    let state = Rc::new(RefCell::new(ConsoleState::default()));

    let console = {
        let h = interp.realm_mut().new_object();
        NanBox::handle(h.to_raw())
    };

    // The printing methods (log/info/warn/error/debug) share Node's
    // `formatWithOptions` (src/host/inspect.rs) and emit via the persisted
    // native logger.
    // (Named as Node's: `info` / `debug` / `dirxml` are copies of `log`,
    // `error` of `warn`.)
    for (name, fn_name) in [
        ("log", "log"),
        ("info", "log"),
        ("debug", "log"),
        ("dirxml", "log"),
        ("warn", "warn"),
        ("error", "warn"),
    ] {
        let st = state.clone();
        let to_err = fn_name == "warn";
        let f = interp.register_fn(fn_name, 0, move |cx, _this, args| {
            let line = super::inspect::format_log(cx, args, to_err)?;
            emit_to(cx, log_idx, st.borrow().indent, &line, to_err);
            Ok(NanBox::undefined())
        });
        if let Some(h) = console.as_handle().map(Handle::from_raw) {
            interp.realm_mut().set_property(h, name, f);
        }
    }

    // clear() — on a terminal stdout, the cursor home and the screen below
    // erased (Node's `cursorTo(0, 0)` + `clearScreenDown`); else nothing.
    add_method(interp, console, "clear", 0, |_cx, _this, _args| {
        if super::stdio::is_streaming() && super::stdio::stdout_is_tty() {
            super::stdio::write_stdout(b"\x1b[1;1H\x1b[0J");
        }
        Ok(NanBox::undefined())
    });

    // dir(obj, options) — `inspect` without custom inspectors.
    let st = state.clone();
    add_method(interp, console, "dir", 2, move |cx, _this, args| {
        let s = super::inspect::inspect_for_dir(cx, arg(args, 0), arg(args, 1))?;
        emit(cx, log_idx, st.borrow().indent, &s);
        Ok(NanBox::undefined())
    });

    // trace(...) — no real stack; prefix "Trace:".
    let st = state.clone();
    add_method(interp, console, "trace", 0, move |cx, _this, args| {
        let line = super::inspect::format_log(cx, args, true)?;
        let indent = st.borrow().indent;
        let text = if args.is_empty() {
            String::from("Trace")
        } else {
            format!("Trace: {line}")
        };
        emit_to(cx, log_idx, indent, &text, true);
        Ok(NanBox::undefined())
    });

    // assert(cond, ...msg) — as `console.warn` with an "Assertion failed"
    // prefix (merged into a string format argument).
    let st = state.clone();
    add_method(interp, console, "assert", 1, move |cx, _this, args| {
        if cx.to_boolean(arg(args, 0)) {
            return Ok(NanBox::undefined());
        }
        let mut rest: Vec<NanBox> = args.iter().skip(1).copied().collect();
        if rest.first().is_some_and(|a| cx.type_of(*a) == "string") {
            let first = cx.to_string(rest[0])?;
            rest[0] = cx.string(&format!("Assertion failed: {first}"));
        } else {
            let label = cx.string("Assertion failed");
            rest.insert(0, label);
        }
        let line = super::inspect::format_log(cx, &rest, true)?;
        let indent = st.borrow().indent;
        emit_to(cx, log_idx, indent, &line, true);
        Ok(NanBox::undefined())
    });

    // table(data, properties) — Node's box-drawn table; non-tabular data is
    // logged.
    let st = state.clone();
    add_method(interp, console, "table", 2, move |cx, _this, args| {
        let data = arg(args, 0);
        let text = match super::inspect::table(cx, data, arg(args, 1))? {
            Some(t) => t,
            None => super::inspect::format_log(cx, &[data], false)?,
        };
        emit(cx, log_idx, st.borrow().indent, &text);
        Ok(NanBox::undefined())
    });

    // group / groupCollapsed (print label, then indent; both named `group`,
    // as Node's)
    for name in ["group", "groupCollapsed"] {
        let st = state.clone();
        let f = interp.register_fn("group", 0, move |cx, _this, args| {
            let indent = st.borrow().indent;
            if !args.is_empty() {
                let line = super::inspect::format_log(cx, args, false)?;
                emit(cx, log_idx, indent, &line);
            }
            st.borrow_mut().indent += 1;
            Ok(NanBox::undefined())
        });
        if let Some(h) = console.as_handle().map(Handle::from_raw) {
            interp.realm_mut().set_property(h, name, f);
        }
    }

    // groupEnd
    let st = state.clone();
    add_method(interp, console, "groupEnd", 0, move |_cx, _this, _args| {
        let mut s = st.borrow_mut();
        if s.indent > 0 {
            s.indent -= 1;
        }
        Ok(NanBox::undefined())
    });

    // count(label?) / countReset(label?)
    let st = state.clone();
    add_method(interp, console, "count", 0, move |cx, _this, args| {
        let label = if is_nullish(arg(args, 0)) {
            String::from("default")
        } else {
            cx.to_string(arg(args, 0))?
        };
        let (indent, n) = {
            let mut s = st.borrow_mut();
            let c = s.counts.entry(label.clone()).or_insert(0);
            *c += 1;
            let n = *c;
            (s.indent, n)
        };
        emit(cx, log_idx, indent, &format!("{label}: {n}"));
        Ok(NanBox::undefined())
    });
    let st = state.clone();
    add_method(interp, console, "countReset", 0, move |cx, _this, args| {
        let label = if is_nullish(arg(args, 0)) {
            String::from("default")
        } else {
            cx.to_string(arg(args, 0))?
        };
        st.borrow_mut().counts.insert(label, 0);
        Ok(NanBox::undefined())
    });

    // time(label?) / timeEnd(label?) / timeLog(label?)
    let st = state.clone();
    add_method(interp, console, "time", 0, move |cx, _this, args| {
        let label = if is_nullish(arg(args, 0)) {
            String::from("default")
        } else {
            cx.to_string(arg(args, 0))?
        };
        st.borrow_mut().timers.insert(label, Instant::now());
        Ok(NanBox::undefined())
    });
    let st = state.clone();
    add_method(interp, console, "timeEnd", 0, move |cx, _this, args| {
        let label = if is_nullish(arg(args, 0)) {
            String::from("default")
        } else {
            cx.to_string(arg(args, 0))?
        };
        let (indent, elapsed) = {
            let mut s = st.borrow_mut();
            let e = s
                .timers
                .remove(&label)
                .map(|t| t.elapsed().as_secs_f64() * 1000.0);
            (s.indent, e)
        };
        if let Some(ms) = elapsed {
            emit(cx, log_idx, indent, &format!("{label}: {ms:.3}ms"));
        }
        Ok(NanBox::undefined())
    });
    let st = state.clone();
    add_method(interp, console, "timeLog", 0, move |cx, _this, args| {
        let label = if is_nullish(arg(args, 0)) {
            String::from("default")
        } else {
            cx.to_string(arg(args, 0))?
        };
        let (indent, elapsed) = {
            let s = st.borrow();
            (
                s.indent,
                s.timers
                    .get(&label)
                    .map(|t| t.elapsed().as_secs_f64() * 1000.0),
            )
        };
        if let Some(ms) = elapsed {
            emit(cx, log_idx, indent, &format!("{label}: {ms:.3}ms"));
        }
        Ok(NanBox::undefined())
    });

    // `declare_global` overwrites the engine's minimal console.
    interp.declare_global("console", console);
}

/// Write `line` (indented) through the persisted native `console.log`.
fn emit(cx: &mut Ctx, log_idx: u32, indent: usize, line: &str) {
    emit_to(cx, log_idx, indent, line, false);
}

/// [`emit`], or — when the host streams its stdio (the CLI, see
/// [`super::stdio`]) — a line written straight to stdout, or to stderr when
/// `to_err` (`console.error` / `warn` / `trace` / `assert`, as in Node).
fn emit_to(cx: &mut Ctx, log_idx: u32, indent: usize, line: &str, to_err: bool) {
    let mut prefixed = if indent > 0 {
        super::inspect::indent_lines(line, &"  ".repeat(indent))
    } else {
        line.to_string()
    };
    if super::stdio::is_streaming() {
        prefixed.push('\n');
        if to_err {
            super::stdio::write_stderr(prefixed.as_bytes());
        } else {
            super::stdio::write_stdout(prefixed.as_bytes());
        }
        return;
    }
    let logv = cx.persistent(log_idx);
    let s = cx.string(&prefixed);
    let _ = cx.call(logv, NanBox::undefined(), &[s]);
}
