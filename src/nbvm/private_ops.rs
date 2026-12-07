//! `Op::PrivateGet` / `Op::PrivateSet` / `Op::PrivateIn` / `Op::PrivateDefine`, shared by the
//! interpreter loop and the compiled tier's helper (`jit_helper_exec_op`) so
//! the two cannot diverge: the site's layout memo (`Realm::private_cached_get`
//! and friends, exact hits only), else the general brand-checked path.

use super::{
    Ctx, FnProto, Op, VmError, is_object_value, private_define, private_get, private_set, vm_error,
};
use crate::heap::Handle;
use crate::nanbox::NanBox;

/// Runs the private-element op `op` (one of the three above; anything else
/// is a no-op) over the registers `regs`.
pub(super) fn exec(
    ctx: &mut Ctx,
    funcs: &[FnProto],
    op: &Op,
    regs: &mut [NanBox],
) -> Result<(), VmError> {
    match op {
        Op::PrivateGet {
            dst,
            obj,
            key,
            cache,
        } => {
            let (o, k) = (regs[*obj as usize], regs[*key as usize]);
            regs[*dst as usize] = match ctx.realm.private_cached_get(o, k, cache) {
                Some(v) => v,
                None => private_get(ctx, funcs, o, k)?,
            };
        }
        Op::PrivateSet {
            obj,
            key,
            src,
            cache,
        } => {
            let (o, k, v) = (
                regs[*obj as usize],
                regs[*key as usize],
                regs[*src as usize],
            );
            if !ctx.realm.private_cached_set(o, k, v, cache) {
                private_set(ctx, funcs, o, k, v)?;
            }
        }
        Op::PrivateIn {
            dst,
            obj,
            key,
            cache,
        } => {
            let (o, k) = (regs[*obj as usize], regs[*key as usize]);
            if let Some(b) = ctx.realm.private_cached_has(o, k, cache) {
                regs[*dst as usize] = NanBox::boolean(b);
                return Ok(());
            }
            match o
                .as_handle()
                .map(Handle::from_raw)
                .filter(|_| is_object_value(&ctx.realm, o))
            {
                Some(h) => {
                    let ks = ctx.realm.to_display_string(k);
                    regs[*dst as usize] = NanBox::boolean(ctx.realm.has_own(h, &ks));
                }
                None => {
                    let ks = ctx.realm.to_display_string(k);
                    let shown = if ctx.realm.type_of_value(o) == "symbol" {
                        alloc::string::String::from("Symbol()")
                    } else {
                        ctx.realm.to_display_string(o)
                    };
                    let m = alloc::format!(
                        "Cannot use 'in' operator to search for '{}' in {shown}",
                        display_name(&ks)
                    );
                    let e = vm_error(ctx, "TypeError", &m);
                    return Err(VmError::Thrown(e));
                }
            }
        }
        Op::PrivateDefine {
            obj,
            key,
            src,
            cache,
        } => {
            let (o, k, v) = (
                regs[*obj as usize],
                regs[*key as usize],
                regs[*src as usize],
            );
            // A private field's add the general path made last time (the same
            // name on the same incoming layout of a plain, extensible object,
            // so the name is absent: no second-initialization error).
            if ctx.realm.field_cached_add(o, k, v, cache, true) {
                return Ok(());
            }
            let before = ctx.realm.field_layout(o);
            private_define(ctx, o, k, &[("", v)])?;
            if let Some(kh) = k.as_handle()
                && let Some(text) = ctx
                    .realm
                    .string_leaf_bytes(Handle::from_raw(kh))
                    .filter(|b| b.last() == Some(&b'f'))
                    .and_then(|b| core::str::from_utf8(b).ok())
                    .map(alloc::string::String::from)
            {
                ctx.realm.field_arm(o, before, &text, cache);
            }
        }
        _ => {}
    }
    Ok(())
}

/// What separates a private method's or accessor's name from its class's
/// in `Op::NewPrivateName`'s name (`m\u{1}iP`: `#m` of instances of class
/// `P`, `s` for a static one).
pub(crate) const CLASS_SEP: char = '\u{1}';

/// How many private names' classes a realm keeps (class evaluations in a
/// loop mint new ones; past this, a brand check names none).
const CLASSES_KEPT: usize = 4096;

/// The name a `Op::NewPrivateName` keys its private name by, its class (if
/// its op names one) noted for brand id `id`.
pub(crate) fn note_class<'a>(realm: &mut crate::realm::Realm, id: u64, name: &'a str) -> &'a str {
    let Some((n, rest)) = name.split_once(CLASS_SEP) else {
        return name;
    };
    let mut chars = rest.chars();
    let is_static = chars.next() == Some('s');
    if realm.private_classes.len() < CLASSES_KEPT {
        realm
            .private_classes
            .insert(id, (alloc::boxed::Box::from(chars.as_str()), is_static));
    }
    n
}

/// The source name (`#m`) of the private key `key`.
pub(crate) fn display_name(key: &str) -> &str {
    key.split('@').next().unwrap_or("").trim_start_matches('\0')
}

/// Whether the private method or accessor of key `key` is a static one, and
/// the name of its class (`anonymous` for an unnamed class).
pub(crate) fn class_of<'r>(realm: &'r crate::realm::Realm, key: &str) -> Option<(bool, &'r str)> {
    let (_, tail) = key.rsplit_once("@v")?;
    let digits = tail.len() - tail.chars().last()?.len_utf8();
    let id: u64 = tail[..digits].parse().ok()?;
    realm.private_classes.get(&id).map(|(c, s)| (*s, &**c))
}

/// A private name's key text, copied out of the realm without allocating
/// when it is short (the usual `"\0#x@v7f"`), so that realm calls taking the
/// key need not hold a borrow of the realm's string.
pub(super) struct KeyText {
    buf: [u8; 64],
    len: usize,
    owned: Option<alloc::string::String>,
}

impl KeyText {
    /// The text of the private name `k` (its display string).
    pub(super) fn of(realm: &crate::realm::Realm, k: NanBox) -> Self {
        let mut t = Self {
            buf: [0; 64],
            len: 0,
            owned: None,
        };
        match k
            .as_handle()
            .and_then(|h| realm.string_leaf_bytes(Handle::from_raw(h)))
            .filter(|b| b.len() <= t.buf.len() && core::str::from_utf8(b).is_ok())
        {
            Some(b) => {
                t.buf[..b.len()].copy_from_slice(b);
                t.len = b.len();
            }
            None => t.owned = Some(realm.to_display_string(k)),
        }
        t
    }

    /// The key followed by `suffix` (an accessor's `":g"` / `":s"` slot).
    pub(super) fn with_suffix(&self, suffix: &str) -> Self {
        let mut t = Self {
            buf: self.buf,
            len: self.len,
            owned: None,
        };
        if self.owned.is_none() && self.len + suffix.len() <= t.buf.len() {
            t.buf[self.len..self.len + suffix.len()].copy_from_slice(suffix.as_bytes());
            t.len += suffix.len();
        } else {
            t.owned = Some(alloc::format!("{}{suffix}", self.as_str()));
        }
        t
    }

    /// The key text.
    pub(super) fn as_str(&self) -> &str {
        match &self.owned {
            Some(s) => s,
            // Copied from a `str` check above (`of` / `with_suffix`).
            None => core::str::from_utf8(&self.buf[..self.len]).unwrap_or(""),
        }
    }
}
