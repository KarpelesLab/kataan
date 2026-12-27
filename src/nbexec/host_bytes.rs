//! Byte-level embedding API (`ROADMAP.md` §4.0): moving bytes between Rust
//! and JS `ArrayBuffer`s / typed arrays / `DataView`s without per-element
//! property traffic.
//!
//! - **Creating**: [`Ctx::new_array_buffer`] / [`Ctx::new_uint8_array`] take
//!   anything that converts into a `Vec<u8>`. A `Vec` is *moved* into the
//!   buffer's backing store (no copy); a `&[u8]` is copied once.
//! - **Reading / writing**: [`Ctx::with_bytes`] / [`Ctx::with_bytes_mut`]
//!   lend the bytes a `BufferSource` views — the whole of an `ArrayBuffer` /
//!   `SharedArrayBuffer`, or exactly the `[byteOffset, byteOffset +
//!   byteLength)` window of a typed array or `DataView` — to a closure.
//!   [`Ctx::copy_bytes`] copies them out.
//!
//! **Why a closure.** A slice into a buffer's store is only valid while
//! nothing can run JS or collect: user code may detach or resize the buffer,
//! and the compacting collector may move the cell that owns the store. The
//! closure receives the slice while the context is borrowed, so it cannot call
//! back into the engine (every engine entry needs the context), and the slice
//! cannot escape it (its lifetime is the closure's). The borrow therefore never
//! spans a safepoint — enforced by the type system, not by convention.
//!
//! **Edge cases.** A detached buffer, and a view that is out of bounds of its
//! (resizable, since shrunk) buffer, lend an empty slice — the bytes such a view
//! exposes to JS (`byteLength` 0). A length-tracking view over a resizable
//! buffer lends its current extent. `with_bytes_mut` refuses (returns `None`)
//! for an immutable `ArrayBuffer` (`transferToImmutable`), whose bytes JS may
//! not change either. Anything that is not a `BufferSource` — including a
//! `Proxy` of one, as in Web IDL — yields `None`.

use super::{
    ARRAY_BUFFER_BYTES, ARRAY_BUFFER_IMMUTABLE, Ctx, DATA_VIEW_BUF, DATA_VIEW_LEN, DATA_VIEW_OFF,
    Interp, SHARED_ARRAY_BUFFER_BRAND, TYPED_ARRAY_KINDS,
};
use crate::heap::Handle;
use crate::nanbox::NanBox;
use crate::realm::typed_elem_size;
use alloc::vec::Vec;

/// What kind of `BufferSource` a value is ([`Ctx::buffer_kind`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BufferKind {
    /// An `ArrayBuffer` (fixed-length, resizable or immutable).
    ArrayBuffer,
    /// A `SharedArrayBuffer`.
    SharedArrayBuffer,
    /// A typed array (`Uint8Array`, `Float64Array`, a Node `Buffer`, ...).
    TypedArray,
    /// A `DataView`.
    DataView,
}

/// The bytes a `BufferSource` exposes: `len` bytes from `off` in the byte
/// store `store`, viewed through the `ArrayBuffer` object `buffer`.
#[derive(Clone, Copy)]
pub(crate) struct ByteWindow {
    pub(crate) kind: BufferKind,
    pub(crate) store: Handle,
    pub(crate) buffer: Handle,
    pub(crate) off: usize,
    pub(crate) len: usize,
}

impl Interp {
    fn hidden_handle(&self, h: Handle, key: &str) -> Option<Handle> {
        self.realm
            .get_property(h, key)
            .and_then(NanBox::as_handle)
            .map(Handle::from_raw)
    }

    fn hidden_index(&self, h: Handle, key: &str) -> Option<Option<usize>> {
        match self.realm.get_property(h, key) {
            None => Some(None),
            Some(v) => v
                .as_number()
                .filter(|&n| n >= 0.0 && (n as usize as f64) == n)
                .map(|n| Some(n as usize)),
        }
    }

    /// The byte window `v` exposes, if it is a `BufferSource` (see the module
    /// docs for detached / out-of-bounds views, which expose zero bytes).
    pub(crate) fn byte_window(&self, v: NanBox) -> Option<ByteWindow> {
        let h = Handle::from_raw(v.as_handle()?);
        // A typed array is its own cell kind.
        if let (Some(store), Some(buffer), Some(off), Some(kind)) = (
            self.realm.typed_buffer(h),
            self.realm.typed_array_object(h),
            self.realm.typed_byte_offset(h),
            self.realm.typed_kind(h),
        ) {
            let cur = self.realm.bytes_len(store).unwrap_or(0);
            // `typed_len` is 0 for an out-of-bounds view; a detached buffer's
            // store is empty, which the clamp below folds to 0 as well.
            let want = self
                .realm
                .typed_len(h)
                .unwrap_or(0)
                .saturating_mul(typed_elem_size(kind));
            let len = want.min(cur.saturating_sub(off));
            return Some(ByteWindow {
                kind: BufferKind::TypedArray,
                store,
                buffer,
                off: if len == 0 { 0 } else { off },
                len,
            });
        }
        // Ordinary objects branded by their internal slots (own, hidden
        // properties — never inherited, so a prototype is not a buffer).
        if let Some(store) = self.hidden_handle(h, ARRAY_BUFFER_BYTES) {
            let kind = if self
                .realm
                .get_property(h, SHARED_ARRAY_BUFFER_BRAND)
                .is_some()
            {
                BufferKind::SharedArrayBuffer
            } else {
                BufferKind::ArrayBuffer
            };
            return Some(ByteWindow {
                kind,
                store,
                buffer: h,
                off: 0,
                len: self.realm.bytes_len(store).unwrap_or(0),
            });
        }
        let buffer = self.hidden_handle(h, DATA_VIEW_BUF)?;
        let store = self.hidden_handle(buffer, ARRAY_BUFFER_BYTES)?;
        let cur = self.realm.bytes_len(store).unwrap_or(0);
        let off = self.hidden_index(h, DATA_VIEW_OFF)?.unwrap_or(0);
        let (off, len) = match self.hidden_index(h, DATA_VIEW_LEN)? {
            // A fixed-length view: out of bounds (no bytes) once the buffer
            // shrank below its extent.
            Some(len) => match off.checked_add(len) {
                Some(end) if end <= cur => (off, len),
                _ => (0, 0),
            },
            // A length-tracking view: to the buffer's current end.
            None if off <= cur => (off, cur - off),
            None => (0, 0),
        };
        Some(ByteWindow {
            kind: BufferKind::DataView,
            store,
            buffer,
            off,
            len,
        })
    }

    /// A fresh `ArrayBuffer` object whose store *is* `bytes` (moved, not
    /// copied).
    pub(crate) fn array_buffer_from_vec(&mut self, bytes: Vec<u8>) -> Handle {
        let store = self.realm.new_bytes(bytes);
        self.array_buffer_object(store)
    }

    /// A fresh `Uint8Array` over a fresh `ArrayBuffer` whose store is `bytes`.
    pub(crate) fn uint8_array_from_vec(&mut self, bytes: Vec<u8>) -> Handle {
        self.uint8_array_from_vec_with_proto(bytes, None)
    }

    /// [`uint8_array_from_vec`](Self::uint8_array_from_vec) with
    /// `[[Prototype]]` `proto` (`%Uint8Array.prototype%` when `None`).
    fn uint8_array_from_vec_with_proto(&mut self, bytes: Vec<u8>, proto: Option<Handle>) -> Handle {
        let len = bytes.len();
        let store = self.realm.new_bytes(bytes);
        let buf = self.array_buffer_object(store);
        match proto.or_else(|| self.intrinsic_proto(TYPED_ARRAY_KINDS[1].0)) {
            Some(proto) => self
                .realm
                .new_typed_array_with_proto(store, buf, 0, len, 1, proto),
            None => self.realm.new_typed_array(store, buf, 0, len, 1),
        }
    }
}

impl Ctx<'_> {
    /// A fresh `ArrayBuffer` holding `bytes`. A `Vec<u8>` becomes the buffer's
    /// backing store as is (no copy); a `&[u8]` is copied once.
    ///
    /// ```
    /// use kataan::Interp;
    /// let mut interp = Interp::new();
    /// interp.with_ctx(|cx| {
    ///     let ab = cx.new_array_buffer(vec![1u8, 2, 3]);
    ///     assert_eq!(cx.byte_length(ab), Some(3));
    ///     assert_eq!(cx.with_bytes(ab, |b| b.to_vec()), Some(vec![1, 2, 3]));
    /// });
    /// ```
    pub fn new_array_buffer(&mut self, bytes: impl Into<Vec<u8>>) -> NanBox {
        let h = self.interp.array_buffer_from_vec(bytes.into());
        NanBox::handle(h.to_raw())
    }

    /// A fresh `Uint8Array` (over a fresh `ArrayBuffer`) holding `bytes`; a
    /// `Vec<u8>` is moved in without copying, as in
    /// [`new_array_buffer`](Self::new_array_buffer).
    pub fn new_uint8_array(&mut self, bytes: impl Into<Vec<u8>>) -> NanBox {
        let h = self.interp.uint8_array_from_vec(bytes.into());
        NanBox::handle(h.to_raw())
    }

    /// Which kind of `BufferSource` `v` is, or `None` if it is not one.
    #[must_use]
    pub fn buffer_kind(&self, v: NanBox) -> Option<BufferKind> {
        self.interp.byte_window(v).map(|w| w.kind)
    }

    /// How many bytes `v` exposes — what [`with_bytes`](Self::with_bytes)
    /// would lend — or `None` if `v` is not a `BufferSource`.
    #[must_use]
    pub fn byte_length(&self, v: NanBox) -> Option<usize> {
        self.interp.byte_window(v).map(|w| w.len)
    }

    /// Runs `f` over the bytes `v` exposes (the whole buffer, or a view's
    /// window), or returns `None` if `v` is not a `BufferSource`. The slice
    /// cannot outlive `f`, and `f` cannot re-enter the engine while it holds
    /// it (see the module docs).
    pub fn with_bytes<R>(&self, v: NanBox, f: impl FnOnce(&[u8]) -> R) -> Option<R> {
        let w = self.interp.byte_window(v)?;
        let bytes = self.interp.realm.bytes_at(w.store)?;
        if let Some(plain) = bytes.plain() {
            return Some(f(plain.get(w.off..w.off + w.len).unwrap_or(&[])));
        }
        // Shared memory other threads may be writing: lend a snapshot.
        let copy = bytes.to_vec(w.off, w.len).unwrap_or_default();
        Some(f(&copy))
    }

    /// [`with_bytes`](Self::with_bytes) with a mutable slice: writes are
    /// visible to JS through every view of the buffer. `None` for a
    /// non-`BufferSource` and for an immutable `ArrayBuffer` (or a view of one).
    pub fn with_bytes_mut<R>(&mut self, v: NanBox, f: impl FnOnce(&mut [u8]) -> R) -> Option<R> {
        let w = self.interp.byte_window(v)?;
        if self
            .interp
            .realm
            .get_property(w.buffer, ARRAY_BUFFER_IMMUTABLE)
            .is_some()
        {
            return None;
        }
        let mut bytes = self.interp.realm.bytes_at_mut(w.store)?;
        if let Some(plain) = bytes.plain_mut() {
            let slice = plain.get_mut(w.off..w.off + w.len).unwrap_or(&mut []);
            return Some(f(slice));
        }
        // Shared memory: lend a snapshot, then store back only the bytes `f`
        // changed, so a concurrent write to a byte `f` left alone survives.
        let before = bytes.as_ref().to_vec(w.off, w.len).unwrap_or_default();
        let mut copy = before.clone();
        let r = f(&mut copy);
        let mut i = 0;
        while i < copy.len() {
            if copy[i] == before[i] {
                i += 1;
                continue;
            }
            let start = i;
            while i < copy.len() && copy[i] != before[i] {
                i += 1;
            }
            bytes.write(w.off + start, &copy[start..i]);
        }
        Some(r)
    }

    /// A copy of the bytes `v` exposes, or `None` if `v` is not a
    /// `BufferSource`.
    #[must_use]
    pub fn copy_bytes(&self, v: NanBox) -> Option<Vec<u8>> {
        self.with_bytes(v, <[u8]>::to_vec)
    }
}

/// Crate-internal helpers for the host's `Buffer` / `node:crypto`.
#[cfg_attr(not(feature = "host"), allow(dead_code))]
impl Ctx<'_> {
    /// `(ArrayBuffer, byteOffset, byteLength)` of a typed array or `DataView`.
    pub(crate) fn view_parts(&self, v: NanBox) -> Option<(NanBox, usize, usize)> {
        let w = self.interp.byte_window(v)?;
        if matches!(
            w.kind,
            BufferKind::ArrayBuffer | BufferKind::SharedArrayBuffer
        ) {
            return None;
        }
        Some((NanBox::handle(w.buffer.to_raw()), w.off, w.len))
    }

    /// The element kind of a typed array (an index into the realm's
    /// typed-array kinds: 0 `Int8Array`, 1 `Uint8Array`, 2
    /// `Uint8ClampedArray`, ...), and its element count.
    pub(crate) fn typed_array_info(&self, v: NanBox) -> Option<(u8, usize)> {
        let h = Handle::from_raw(v.as_handle()?);
        let kind = self.interp.realm.typed_kind(h)?;
        Some((kind, self.interp.realm.typed_len(h).unwrap_or(0)))
    }

    /// A fresh `Uint8Array` viewing `[off, off + len)` of the `ArrayBuffer`
    /// `buffer`, with `[[Prototype]]` `proto`.
    pub(crate) fn uint8_view_with_proto(
        &mut self,
        buffer: NanBox,
        off: usize,
        len: usize,
        proto: NanBox,
    ) -> Option<NanBox> {
        let b = Handle::from_raw(buffer.as_handle()?);
        let proto = proto.as_handle().map(Handle::from_raw);
        let view = self
            .interp
            .typed_array_over_with_proto(b, 1, off, len, proto)?;
        Some(NanBox::handle(view.to_raw()))
    }

    /// A fresh `Uint8Array` over `bytes` (moved in) with `[[Prototype]]`
    /// `proto` — a `Buffer` when `proto` is `Buffer.prototype`.
    pub(crate) fn new_uint8_array_with_proto(&mut self, bytes: Vec<u8>, proto: NanBox) -> NanBox {
        let proto = proto.as_handle().map(Handle::from_raw);
        let view = self.interp.uint8_array_from_vec_with_proto(bytes, proto);
        NanBox::handle(view.to_raw())
    }

    /// An internal (hidden) property of `obj`, read without running code.
    pub(crate) fn hidden_get(&self, obj: NanBox, key: &str) -> Option<NanBox> {
        let h = Handle::from_raw(obj.as_handle()?);
        self.interp.realm.get_property(h, key)
    }

    /// Runs `f` over the WTF-8 bytes of the string `v` (lone surrogates kept
    /// as their 3-byte WTF-8 form), or `None` if `v` is not a string. A flat
    /// string is lent without a copy.
    pub(crate) fn with_string_wtf8<R>(&self, v: NanBox, f: impl FnOnce(&[u8]) -> R) -> Option<R> {
        let h = Handle::from_raw(v.as_handle()?);
        if !self.interp.realm.is_string_handle(h) {
            return None;
        }
        let rope = self.interp.realm.string_rope(h)?;
        if let Some(b) = rope.as_leaf_bytes() {
            return Some(f(b));
        }
        Some(f(&rope.materialize_bytes()))
    }

    /// The UTF-16 length of the string `v` (`None` when not a string).
    pub(crate) fn string_utf16_len(&self, v: NanBox) -> Option<usize> {
        let h = Handle::from_raw(v.as_handle()?);
        if !self.interp.realm.is_string_handle(h) {
            return None;
        }
        self.interp.realm.string_utf16_len(h)
    }

    /// A string from WTF-8 `bytes` (lone surrogates preserved).
    pub(crate) fn string_from_wtf8(&mut self, bytes: Vec<u8>) -> NanBox {
        NanBox::handle(self.interp.realm.new_string_wtf8(bytes).to_raw())
    }

    /// A string from WTF-8 `bytes` (moved in) whose UTF-16 length `units`
    /// the caller knows exactly.
    pub(crate) fn string_from_wtf8_units(&mut self, bytes: Vec<u8>, units: usize) -> NanBox {
        let rope = crate::rope::Rope::from_wtf8_units(bytes, units);
        NanBox::handle(self.interp.realm.new_string_from_rope(rope).to_raw())
    }

    /// A string from ASCII `bytes` (its UTF-16 length known up front).
    pub(crate) fn string_from_ascii(&mut self, bytes: &[u8]) -> NanBox {
        debug_assert!(bytes.is_ascii());
        let rope = crate::rope::Rope::from_ascii_bytes(bytes);
        NanBox::handle(self.interp.realm.new_string_from_rope(rope).to_raw())
    }

    /// A `BigInt` of value `n`.
    pub(crate) fn new_bigint_i128(&mut self, n: i128) -> NanBox {
        let b = crate::bignum::BigInt::from_i128(n);
        NanBox::handle(self.interp.realm.new_bigint(b).to_raw())
    }

    /// The value of the `BigInt` `v`: `None` when `v` is not a `BigInt`,
    /// `Some(None)` when it does not fit an `i128`.
    pub(crate) fn bigint_i128(&self, v: NanBox) -> Option<Option<i128>> {
        let h = Handle::from_raw(v.as_handle()?);
        let b = self.interp.realm.bigint_at(h)?;
        Some(b.to_i128())
    }
}

#[cfg(test)]
mod tests {
    use super::BufferKind;
    use crate::nanbox::NanBox;
    use crate::nbexec::Interp;
    use alloc::boxed::Box;
    use alloc::vec;
    use alloc::vec::Vec;

    fn eval(interp: &mut Interp, src: &str) -> NanBox {
        let program = crate::parser::Parser::parse_program(src).expect("parses");
        let program: &'static crate::ast::Program = Box::leak(Box::new(program));
        interp.run(program).expect("runs")
    }

    fn bytes_of(interp: &mut Interp, src: &str) -> Option<Vec<u8>> {
        let v = eval(interp, src);
        interp.with_ctx(|cx| cx.copy_bytes(v))
    }

    #[test]
    fn views_lend_their_window() {
        let mut i = Interp::new();
        eval(
            &mut i,
            "var ab = new ArrayBuffer(8); var u = new Uint8Array(ab);\
             for (var k = 0; k < 8; k++) u[k] = k + 1;",
        );
        assert_eq!(bytes_of(&mut i, "ab"), Some(vec![1, 2, 3, 4, 5, 6, 7, 8]));
        assert_eq!(bytes_of(&mut i, "u.subarray(2, 5)"), Some(vec![3, 4, 5]));
        assert_eq!(
            bytes_of(&mut i, "new Uint16Array(ab, 2, 2)"),
            Some(vec![3, 4, 5, 6])
        );
        assert_eq!(bytes_of(&mut i, "new DataView(ab, 5)"), Some(vec![6, 7, 8]));
        assert_eq!(bytes_of(&mut i, "new DataView(ab, 1, 2)"), Some(vec![2, 3]));
        assert_eq!(bytes_of(&mut i, "[1, 2]"), None);
        assert_eq!(bytes_of(&mut i, "'ab'"), None);
        assert_eq!(bytes_of(&mut i, "new Proxy(u, {})"), None);
        assert_eq!(bytes_of(&mut i, "Object.create(u)"), None);
        let kinds: Vec<Option<BufferKind>> = [
            "ab",
            "u",
            "new DataView(ab)",
            "new SharedArrayBuffer(2)",
            "({})",
        ]
        .iter()
        .map(|s| {
            let v = eval(&mut i, s);
            i.with_ctx(|cx| cx.buffer_kind(v))
        })
        .collect();
        assert_eq!(
            kinds,
            [
                Some(BufferKind::ArrayBuffer),
                Some(BufferKind::TypedArray),
                Some(BufferKind::DataView),
                Some(BufferKind::SharedArrayBuffer),
                None
            ]
        );
    }

    #[test]
    fn detached_resized_and_immutable_buffers() {
        let mut i = Interp::new();
        eval(
            &mut i,
            "var r = new ArrayBuffer(4, { maxByteLength: 16 });\
             var track = new Uint8Array(r, 1); var fixed = new Uint8Array(r, 0, 4);\
             var dvt = new DataView(r, 2); new Uint8Array(r).set([9, 8, 7, 6]);",
        );
        assert_eq!(bytes_of(&mut i, "track"), Some(vec![8, 7, 6]));
        assert_eq!(
            bytes_of(&mut i, "r.resize(6); track"),
            Some(vec![8, 7, 6, 0, 0])
        );
        assert_eq!(bytes_of(&mut i, "dvt"), Some(vec![7, 6, 0, 0]));
        // Shrunk below the fixed view's extent: out of bounds, no bytes.
        assert_eq!(bytes_of(&mut i, "r.resize(2); fixed"), Some(vec![]));
        assert_eq!(bytes_of(&mut i, "track"), Some(vec![8]));
        assert_eq!(bytes_of(&mut i, "dvt"), Some(vec![]));
        // Detached by `transfer`.
        assert_eq!(
            bytes_of(
                &mut i,
                "var d = new Uint8Array([1, 2]); d.buffer.transfer(); d"
            ),
            Some(vec![])
        );
        assert_eq!(bytes_of(&mut i, "d.buffer"), Some(vec![]));
        // Immutable: readable, not writable.
        let v = eval(&mut i, "new Uint8Array([5]).buffer.transferToImmutable()");
        i.with_ctx(|cx| {
            assert_eq!(cx.copy_bytes(v), Some(vec![5]));
            assert_eq!(cx.with_bytes_mut(v, |b| b[0] = 1), None);
        });
    }

    #[test]
    fn rust_bytes_round_trip_through_js() {
        let mut i = Interp::new();
        let (ab, u) = i.with_ctx(|cx| {
            let ab = cx.new_array_buffer(vec![1u8, 2, 3]);
            let u = cx.new_uint8_array(&b"hey"[..]);
            (cx.persist(ab), cx.persist(u))
        });
        let ab = i.persistent(ab).unwrap();
        let u = i.persistent(u).unwrap();
        i.declare_global("ab", ab);
        i.declare_global("u", u);
        let s = eval(
            &mut i,
            "new Uint8Array(ab)[1] = 20; [ab instanceof ArrayBuffer, u instanceof Uint8Array,\
             u.buffer.byteLength, String.fromCharCode.apply(null, u), ab.byteLength].join()",
        );
        assert_eq!(i.display(s), "true,true,3,hey,3");
        let ab = eval(&mut i, "ab");
        let u = eval(&mut i, "u");
        i.with_ctx(|cx| {
            assert_eq!(cx.copy_bytes(ab), Some(vec![1, 20, 3]));
            cx.with_bytes_mut(u, |b| b.copy_from_slice(b"HEY")).unwrap();
        });
        let s = eval(&mut i, "String.fromCharCode.apply(null, u)");
        assert_eq!(i.display(s), "HEY");
    }

    #[test]
    fn scoped_byte_api() {
        let mut i = Interp::new();
        let n = i.with_scope(|s| {
            let u = s.new_uint8_array(vec![7u8; 10]);
            let ab = s.new_array_buffer(Vec::new());
            assert_eq!(s.byte_length(ab), Some(0));
            assert_eq!(s.buffer_kind(u), Some(BufferKind::TypedArray));
            s.with_bytes_mut(u, |b| b[9] = 1);
            s.with_bytes(u, |b| b.iter().map(|&x| u32::from(x)).sum::<u32>())
        });
        assert_eq!(n, Some(64));
    }
}
