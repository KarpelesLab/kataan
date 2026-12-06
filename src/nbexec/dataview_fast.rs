//! `DataView.prototype.get*` / `set*` without the by-name dispatch.
//!
//! A first-class DataView accessor is a bound native that re-dispatches
//! through `call_method` by its name, which walks the whole by-name cascade
//! (a probe for every other receiver kind) before it reaches the DataView arm
//! in `method_dispatch`; a `dv.getInt32(off, true)` cost about 4,000
//! instructions, so a byte-code interpreter keeping its memory in a DataView
//! ran at 150 ns per load.
//!
//! [`dataview_fast`] is that arm's work for the calls where none of its steps
//! can run code or throw: a Number offset that is already a valid index (an
//! integer in `[0, 2**53)`, so `ToIndex` is the identity), a Number value for
//! a set (so `ToNumber` is the identity), a buffer that is neither detached
//! nor immutable, a view in bounds, and an access inside it. It reads the same
//! hidden slots in the same way and stores the same bits. Anything else
//! answers `None` and the caller takes the general path, which raises the
//! spec's errors in the spec's order. BigInt and Float16 accessors are not
//! served here.

use super::{
    ARRAY_BUFFER_BYTES, ARRAY_BUFFER_DETACHED, ARRAY_BUFFER_IMMUTABLE, DATA_VIEW_BUF,
    DATA_VIEW_LEN, DATA_VIEW_OFF, trunc_toward_zero,
};
use crate::heap::Handle;
use crate::nanbox::NanBox;
use crate::realm::Realm;

/// One `DataView` accessor served by [`dataview_fast`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct DvAccess {
    /// A `set*` (else a `get*`).
    pub set: bool,
    /// The element size in bytes: 1, 2, 4 or 8.
    pub size: u8,
    /// A signed integer type.
    pub signed: bool,
    /// `Float32` / `Float64`.
    pub float: bool,
    /// `BigInt64` / `BigUint64` (only from [`dv_access_any`]: compiled
    /// code's inline accessor serves Number types only).
    pub big: bool,
}

/// The accessor named `name` (`getInt8` … `setFloat64`), or `None` for any
/// other name, a BigInt accessor or a Float16 one.
pub(crate) fn dv_access_for(name: &[u8]) -> Option<DvAccess> {
    let (set, ty) = match name {
        [b'g', b'e', b't', rest @ ..] => (false, rest),
        [b's', b'e', b't', rest @ ..] => (true, rest),
        _ => return None,
    };
    let (size, signed, float) = match ty {
        b"Int8" => (1, true, false),
        b"Uint8" => (1, false, false),
        b"Int16" => (2, true, false),
        b"Uint16" => (2, false, false),
        b"Int32" => (4, true, false),
        b"Uint32" => (4, false, false),
        b"Float32" => (4, false, true),
        b"Float64" => (8, false, true),
        _ => return None,
    };
    Some(DvAccess {
        set,
        size,
        signed,
        float,
        big: false,
    })
}

/// [`dv_access_for`], and also the BigInt accessors (`getBigInt64` …
/// `setBigUint64`), for [`dataview_fast`] itself.
pub(crate) fn dv_access_any(name: &[u8]) -> Option<DvAccess> {
    if let Some(acc) = dv_access_for(name) {
        return Some(acc);
    }
    let (set, signed) = match name {
        b"getBigInt64" => (false, true),
        b"getBigUint64" => (false, false),
        b"setBigInt64" => (true, true),
        b"setBigUint64" => (true, false),
        _ => return None,
    };
    Some(DvAccess {
        set,
        size: 8,
        signed,
        float: false,
        big: true,
    })
}

/// What compiled code's inline accessor (`crate::jit::dataview`) keeps
/// about the view `h` for the view's whole life: its `[[ViewedArrayBuffer]]`'s
/// byte store (an `Owned` one, which a detach empties and a resize resizes
/// in place, so its current length is read on every access), its
/// `[[ByteOffset]]`, and the end of its extent (`[[ByteOffset]] +
/// [[ByteLength]]`, or `u64::MAX` for a length-tracking view, whose extent
/// ends with its buffer). The three internal slots never change once the view
/// is made. `None` for anything else, a buffer detached now, or, for a
/// `set*` (`set`), an immutable buffer (a buffer is made immutable only when
/// it is made, before any view of it exists).
#[cfg(all(feature = "jit", jit_native))]
pub(crate) fn dv_view_facts(realm: &Realm, h: Handle, set: bool) -> Option<(Handle, u64, u64)> {
    let slot_handle = |realm: &Realm, h: Handle, key: &str| {
        realm
            .get_property(h, key)
            .and_then(NanBox::as_handle)
            .map(Handle::from_raw)
    };
    if realm.jit_object(h).is_none() || realm.is_host_exotic(h) {
        return None;
    }
    let buf = slot_handle(realm, h, DATA_VIEW_BUF)?;
    if realm.get_property(buf, ARRAY_BUFFER_DETACHED).is_some()
        || (set && realm.get_property(buf, ARRAY_BUFFER_IMMUTABLE).is_some())
    {
        return None;
    }
    let bh = slot_handle(realm, buf, ARRAY_BUFFER_BYTES)?;
    if !realm.jit_owned_bytes(bh) {
        return None;
    }
    let num = |key: &str| {
        realm
            .get_property(h, key)
            .and_then(NanBox::as_number)
            .filter(|n| (0.0..9_007_199_254_740_992.0).contains(n) && n.fract() == 0.0)
            .map(|n| n as u64)
    };
    let base = match realm.get_property(h, DATA_VIEW_OFF) {
        None => 0,
        Some(_) => num(DATA_VIEW_OFF)?,
    };
    let end = match realm.get_property(h, DATA_VIEW_LEN) {
        None => u64::MAX,
        Some(_) => base.checked_add(num(DATA_VIEW_LEN)?)?,
    };
    Some((bh, base, end))
}

/// `dv.<acc>(offset, …rest)` when no step of `GetViewValue` / `SetViewValue`
/// can run code or throw (see the module docs); `None` means "take the general
/// path", having changed nothing. `rest` is `[littleEndian]` for a get and
/// `[value, littleEndian]` for a set. A set answers `undefined`.
pub(crate) fn dataview_fast(
    realm: &mut Realm,
    recv: NanBox,
    acc: DvAccess,
    offset: NanBox,
    rest: [NanBox; 2],
) -> Option<NanBox> {
    let as_handle = |v: Option<NanBox>| v.and_then(NanBox::as_handle).map(Handle::from_raw);
    let h = Handle::from_raw(recv.as_handle()?);
    // (The view's and its buffer's hidden slots, read by layout.)
    let [buf, view_off, view_len] =
        realm.hidden_slots(h, &[DATA_VIEW_BUF, DATA_VIEW_OFF, DATA_VIEW_LEN], 0)?;
    let buf = as_handle(buf)?;
    let [bytes, detached, immutable] = realm.hidden_slots(
        buf,
        &[
            ARRAY_BUFFER_BYTES,
            ARRAY_BUFFER_DETACHED,
            ARRAY_BUFFER_IMMUTABLE,
        ],
        1,
    )?;
    if acc.set && immutable.is_some() {
        return None;
    }
    // ToIndex(requestIndex) is the identity on an integral Number in range.
    let off = offset.as_number()?;
    if !(0.0..9_007_199_254_740_992.0).contains(&off) || (off as u64) as f64 != off {
        return None;
    }
    // A BigInt set's value is a BigInt (`ToBigInt` the identity): its
    // two's-complement low 64 bits are what `ToBigInt64` / `ToBigUint64`
    // keep, the same bits either way.
    let big_bits = if acc.big && acc.set {
        let b = realm.bigint_ref(as_handle(Some(rest[0]))?)?;
        Some(b.low_u64())
    } else {
        None
    };
    let (value, le) = if acc.set && acc.big {
        (Some(0.0), realm.truthy(rest[1]))
    } else if acc.set {
        (Some(rest[0].as_number()?), realm.truthy(rest[1]))
    } else {
        (None, realm.truthy(rest[0]))
    };
    if detached.is_some() {
        return None;
    }
    let bh = as_handle(bytes)?;
    let base = view_off.and_then(|n| n.as_number()).unwrap_or(0.0) as usize;
    let total = realm.bytes_len(bh).unwrap_or(0);
    let recorded = view_len.and_then(|n| n.as_number()).map(|n| n as usize);
    let oob = match recorded {
        Some(len) => base.checked_add(len).is_none_or(|end| end > total),
        None => base > total,
    };
    if oob {
        return None;
    }
    let view_len = recorded
        .unwrap_or(total.saturating_sub(base))
        .min(total.saturating_sub(base));
    let size = usize::from(acc.size);
    let r = usize::try_from(off as u64).ok()?;
    if !r.checked_add(size).is_some_and(|end| end <= view_len) {
        return None;
    }
    let abs = base.checked_add(r)?;
    if abs.checked_add(size)? > total {
        return None;
    }
    if let Some(v) = value {
        let bits: u64 = if let Some(b) = big_bits {
            b
        } else if acc.float {
            if size == 4 {
                u64::from((v as f32).to_bits())
            } else {
                v.to_bits()
            }
        } else if v.abs() < 9_223_372_036_854_775_808.0 {
            // Below 2^63 in magnitude the truncation is exact as an `i64`,
            // whose two's-complement low bits are the value modulo
            // 2^(8*size) (a NaN fails the bound).
            (v as i64 as u64) & ((1u64 << (8 * size)) - 1)
        } else if v.is_finite() {
            // The integer types take the value modulo 2^(8*size), as the
            // general path does.
            const TWO32: f64 = 4_294_967_296.0;
            let m = trunc_toward_zero(v) % TWO32;
            let t = (if m < 0.0 { m + TWO32 } else { m }) as u64;
            t & ((1u64 << (8 * size)) - 1)
        } else {
            0
        };
        let mut bytes = realm.bytes_at_mut(bh)?;
        // The low `size` bytes of `bits`, in the requested order.
        let (le_bytes, be_bytes) = (bits.to_le_bytes(), bits.to_be_bytes());
        let src = if le {
            &le_bytes[..size]
        } else {
            &be_bytes[8 - size..]
        };
        if !bytes.write(abs, src) {
            return None;
        }
        return Some(NanBox::undefined());
    }
    let mut src = [0u8; 8];
    if !realm.bytes_at(bh)?.read(abs, &mut src[..size]) {
        return None;
    }
    let src = &src[..size];
    let mut word = [0u8; 8];
    let bits = if le {
        word[..size].copy_from_slice(src);
        u64::from_le_bytes(word)
    } else {
        word[8 - size..].copy_from_slice(src);
        u64::from_be_bytes(word)
    };
    if acc.big {
        let v = if acc.signed {
            i128::from(bits as i64)
        } else {
            i128::from(bits)
        };
        let b = crate::bignum::BigInt::from_i128(v);
        return Some(NanBox::handle(realm.new_bigint(b).to_raw()));
    }
    let n = if acc.float {
        if size == 4 {
            f64::from(f32::from_bits(bits as u32))
        } else {
            f64::from_bits(bits)
        }
    } else if acc.signed && bits & (1 << (8 * size - 1)) != 0 {
        (bits as i64 - (1i64 << (8 * size))) as f64
    } else {
        bits as f64
    };
    Some(NanBox::number(n))
}
