//! The common envelope of Kataan's serialized artifacts — compiled bytecode
//! (`KTBC`, [`crate::bytecode`]) and heap snapshots (`KSNP`,
//! [`crate::snapshot`]) — and the content-addressed [`store`](crate::artifact::store) that persists
//! them (`ROADMAP.md` §2.3 / §6 "Serializable, host-native artifacts").
//!
//! # Envelope
//!
//! ```text
//! offset size  field
//!      0    4  magic          b"KTBC" / b"KSNP"
//!      4    1  byte order     0 = little-endian, 1 = big-endian (of every
//!                             multi-byte field after this one)
//!      5    1  reserved       must be 0
//!      6    2  version        the format version (in `byte order`)
//!      8    4  flags          format-specific flags; unknown bits rejected
//!     12    4  payload length exact byte count of the payload that follows
//!     16    8  checksum       FNV-1a 64 of the payload
//!     24    …  payload
//! ```
//!
//! Integers are written in the **writing host's** native byte order (§6: a
//! host-native encoding, not a canonical one), recorded in the order byte. A
//! reader on a host of the other order still decodes the artifact — every
//! multi-byte read honors the recorded order — and the [`store`](crate::artifact::store) converts such
//! an artifact once to the native order and re-caches it, so later loads take
//! the native path.
//!
//! The checksum guards against corruption (a truncated write, bit rot, a stale
//! file from another build); it is *not* an authenticator. A version, flags or
//! checksum mismatch means "recompile / re-snapshot", never "trust anyway".
//!
//! Pure, safe `alloc`-only Rust.

use alloc::rc::Rc;
use alloc::vec::Vec;

pub mod cache;
#[cfg(all(feature = "std", target_os = "linux", target_arch = "x86_64"))]
pub mod mmap;
pub mod script;
pub mod store;

/// An artifact's bytes, immutable and shared: every runtime (and every lazily
/// loaded function body, see [`crate::nbvm::Body`]) that loads the same
/// artifact reads this one buffer instead of a copy of its own — a heap
/// buffer, or (Linux x86-64, `artifact::mmap`) a read-only file mapping,
/// whose pages the kernel also shares between processes.
#[derive(Clone)]
pub enum SharedBytes {
    /// Bytes on the heap.
    Heap(Rc<[u8]>),
    /// A read-only mapping of a store file.
    #[cfg(all(feature = "std", target_os = "linux", target_arch = "x86_64"))]
    Mapped(Rc<mmap::Mapping>),
}

impl SharedBytes {
    /// Whether `a` and `b` are the same buffer (not merely equal bytes).
    #[must_use]
    pub fn ptr_eq(a: &Self, b: &Self) -> bool {
        core::ptr::eq(a.as_ptr(), b.as_ptr()) && a.len() == b.len()
    }

    /// Whether the bytes are a file mapping (zero-copy from the page cache).
    #[must_use]
    pub fn is_mapped(&self) -> bool {
        match self {
            SharedBytes::Heap(_) => false,
            #[cfg(all(feature = "std", target_os = "linux", target_arch = "x86_64"))]
            SharedBytes::Mapped(_) => true,
        }
    }

    /// How many holders share this buffer (the store's entry included).
    #[must_use]
    pub fn holders(&self) -> usize {
        match self {
            SharedBytes::Heap(b) => Rc::strong_count(b),
            #[cfg(all(feature = "std", target_os = "linux", target_arch = "x86_64"))]
            SharedBytes::Mapped(m) => Rc::strong_count(m),
        }
    }
}

impl core::ops::Deref for SharedBytes {
    type Target = [u8];
    #[inline]
    fn deref(&self) -> &[u8] {
        match self {
            SharedBytes::Heap(b) => b,
            #[cfg(all(feature = "std", target_os = "linux", target_arch = "x86_64"))]
            SharedBytes::Mapped(m) => m.bytes(),
        }
    }
}

impl AsRef<[u8]> for SharedBytes {
    fn as_ref(&self) -> &[u8] {
        self
    }
}

impl From<Vec<u8>> for SharedBytes {
    fn from(v: Vec<u8>) -> Self {
        SharedBytes::Heap(Rc::from(v))
    }
}

impl From<&[u8]> for SharedBytes {
    fn from(v: &[u8]) -> Self {
        SharedBytes::Heap(Rc::from(v))
    }
}

impl From<Rc<[u8]>> for SharedBytes {
    fn from(v: Rc<[u8]>) -> Self {
        SharedBytes::Heap(v)
    }
}

impl core::fmt::Debug for SharedBytes {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let kind = if self.is_mapped() { "mapped" } else { "heap" };
        write!(f, "SharedBytes({kind}, {} bytes)", self.len())
    }
}

/// Bytes before the payload.
pub const HEADER_LEN: usize = 24;

/// The byte order an artifact's multi-byte fields are written in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ByteOrder {
    /// Little-endian (x86-64, AArch64 in its usual mode, …).
    Little,
    /// Big-endian (s390x, some PowerPC/MIPS hosts, …).
    Big,
}

impl ByteOrder {
    /// The order of the host this code runs on.
    #[must_use]
    pub const fn native() -> Self {
        if cfg!(target_endian = "big") {
            ByteOrder::Big
        } else {
            ByteOrder::Little
        }
    }

    /// The other order.
    #[must_use]
    pub const fn swapped(self) -> Self {
        match self {
            ByteOrder::Little => ByteOrder::Big,
            ByteOrder::Big => ByteOrder::Little,
        }
    }

    fn tag(self) -> u8 {
        match self {
            ByteOrder::Little => 0,
            ByteOrder::Big => 1,
        }
    }

    /// `v` in this order.
    #[must_use]
    pub fn u16_bytes(self, v: u16) -> [u8; 2] {
        match self {
            ByteOrder::Little => v.to_le_bytes(),
            ByteOrder::Big => v.to_be_bytes(),
        }
    }

    /// `v` in this order.
    #[must_use]
    pub fn u32_bytes(self, v: u32) -> [u8; 4] {
        match self {
            ByteOrder::Little => v.to_le_bytes(),
            ByteOrder::Big => v.to_be_bytes(),
        }
    }

    /// `v` in this order.
    #[must_use]
    pub fn u64_bytes(self, v: u64) -> [u8; 8] {
        match self {
            ByteOrder::Little => v.to_le_bytes(),
            ByteOrder::Big => v.to_be_bytes(),
        }
    }

    /// Reads a `u16` written in this order.
    #[must_use]
    pub fn read_u16(self, b: [u8; 2]) -> u16 {
        match self {
            ByteOrder::Little => u16::from_le_bytes(b),
            ByteOrder::Big => u16::from_be_bytes(b),
        }
    }

    /// Reads a `u32` written in this order.
    #[must_use]
    pub fn read_u32(self, b: [u8; 4]) -> u32 {
        match self {
            ByteOrder::Little => u32::from_le_bytes(b),
            ByteOrder::Big => u32::from_be_bytes(b),
        }
    }

    /// Reads a `u64` written in this order.
    #[must_use]
    pub fn read_u64(self, b: [u8; 8]) -> u64 {
        match self {
            ByteOrder::Little => u64::from_le_bytes(b),
            ByteOrder::Big => u64::from_be_bytes(b),
        }
    }
}

/// The FNV-1a 64-bit hash of `bytes` — the envelope checksum, and the content
/// address of the [`store`](crate::artifact::store).
#[must_use]
pub fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// A parsed envelope.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    /// The artifact kind's magic.
    pub magic: [u8; 4],
    /// The order of every multi-byte field.
    pub order: ByteOrder,
    /// The format version.
    pub version: u16,
    /// Format-specific flags.
    pub flags: u32,
    /// The payload's checksum as recorded.
    pub checksum: u64,
}

/// Why an envelope was rejected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnvelopeError {
    /// Shorter than a header.
    Truncated,
    /// Not this kind of artifact.
    BadMagic,
    /// An unknown byte-order tag, or a nonzero reserved byte.
    BadOrder(u8),
    /// A version this build does not read.
    BadVersion(u16),
    /// Flags this build does not understand.
    BadFlags(u32),
    /// The recorded payload length is not the bytes that follow.
    BadLength {
        /// as recorded
        recorded: u32,
        /// actually present
        actual: usize,
    },
    /// The payload does not hash to the recorded checksum.
    BadChecksum,
}

/// Wraps `payload` in an envelope written in `order`.
#[must_use]
pub fn seal(
    magic: &[u8; 4],
    order: ByteOrder,
    version: u16,
    flags: u32,
    payload: &[u8],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER_LEN + payload.len());
    out.extend_from_slice(magic);
    out.push(order.tag());
    out.push(0);
    out.extend_from_slice(&order.u16_bytes(version));
    out.extend_from_slice(&order.u32_bytes(flags));
    out.extend_from_slice(&order.u32_bytes(payload.len() as u32));
    out.extend_from_slice(&order.u64_bytes(fnv1a64(payload)));
    out.extend_from_slice(payload);
    out
}

/// Reads the envelope of `bytes` without checking version, flags or the
/// checksum (see [`open`]): magic, order and the exact payload length only.
///
/// # Errors
/// [`EnvelopeError`] for a short buffer, wrong magic, a bad order byte, or a
/// payload length that is not the bytes present.
pub fn peek<'a>(bytes: &'a [u8], magic: &[u8; 4]) -> Result<(Header, &'a [u8]), EnvelopeError> {
    if bytes.len() < HEADER_LEN {
        return Err(if bytes.len() >= 4 && &bytes[..4] != magic {
            EnvelopeError::BadMagic
        } else {
            EnvelopeError::Truncated
        });
    }
    if &bytes[..4] != magic {
        return Err(EnvelopeError::BadMagic);
    }
    let order = match bytes[4] {
        0 => ByteOrder::Little,
        1 => ByteOrder::Big,
        t => return Err(EnvelopeError::BadOrder(t)),
    };
    if bytes[5] != 0 {
        return Err(EnvelopeError::BadOrder(bytes[5]));
    }
    let version = order.read_u16([bytes[6], bytes[7]]);
    let flags = order.read_u32([bytes[8], bytes[9], bytes[10], bytes[11]]);
    let recorded = order.read_u32([bytes[12], bytes[13], bytes[14], bytes[15]]);
    let mut c = [0u8; 8];
    c.copy_from_slice(&bytes[16..24]);
    let checksum = order.read_u64(c);
    let payload = &bytes[HEADER_LEN..];
    if recorded as usize != payload.len() {
        return Err(EnvelopeError::BadLength {
            recorded,
            actual: payload.len(),
        });
    }
    Ok((
        Header {
            magic: *magic,
            order,
            version,
            flags,
            checksum,
        },
        payload,
    ))
}

/// Opens an envelope: [`peek`], then the version must be `version`, no flag
/// outside `known_flags` may be set, and the payload must hash to the recorded
/// checksum.
///
/// # Errors
/// [`EnvelopeError`] naming the first check that failed.
pub fn open<'a>(
    bytes: &'a [u8],
    magic: &[u8; 4],
    version: u16,
    known_flags: u32,
) -> Result<(Header, &'a [u8]), EnvelopeError> {
    let (h, payload) = peek(bytes, magic)?;
    if h.version != version {
        return Err(EnvelopeError::BadVersion(h.version));
    }
    if h.flags & !known_flags != 0 {
        return Err(EnvelopeError::BadFlags(h.flags));
    }
    if fnv1a64(payload) != h.checksum {
        return Err(EnvelopeError::BadChecksum);
    }
    Ok((h, payload))
}

/// The current host's tag: pointer width, byte order and architecture family.
/// Artifacts are written in the host's native order, so the [`store`](crate::artifact::store) keys
/// them per host (a different-order host's artifact is converted, not reused
/// as is). Stable for a given build target.
#[must_use]
pub fn host_tag() -> u32 {
    host_tag_for(ByteOrder::native())
}

/// [`host_tag`] of this host's pointer width and architecture with byte order
/// `order` — the tag a same-family host of the other order files its artifacts
/// under.
#[must_use]
pub fn host_tag_for(order: ByteOrder) -> u32 {
    let ptr_bits = (core::mem::size_of::<usize>() as u32) & 0xff;
    let little = u32::from(order == ByteOrder::Little);
    let arch: u32 = if cfg!(target_arch = "x86_64") {
        1
    } else if cfg!(target_arch = "aarch64") {
        2
    } else if cfg!(target_arch = "x86") {
        3
    } else {
        0
    };
    (ptr_bits << 8) | (little << 4) | arch
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn envelope_round_trips_in_both_orders() {
        for order in [ByteOrder::Little, ByteOrder::Big] {
            let b = seal(b"TEST", order, 7, 1, b"payload");
            let (h, p) = open(&b, b"TEST", 7, 1).expect("opens");
            assert_eq!(
                (h.order, h.version, h.flags, p),
                (order, 7, 1, &b"payload"[..])
            );
        }
    }

    #[test]
    fn envelope_rejects_each_mismatch() {
        let b = seal(b"TEST", ByteOrder::native(), 7, 0, b"payload");
        assert_eq!(open(&b, b"NOPE", 7, 0), Err(EnvelopeError::BadMagic));
        assert_eq!(open(&b, b"TEST", 8, 0), Err(EnvelopeError::BadVersion(7)));
        assert_eq!(open(&b[..10], b"TEST", 7, 0), Err(EnvelopeError::Truncated));
        let mut t = b.clone();
        t.push(0);
        assert!(matches!(
            open(&t, b"TEST", 7, 0),
            Err(EnvelopeError::BadLength { .. })
        ));
        let mut c = b.clone();
        *c.last_mut().unwrap() ^= 1;
        assert_eq!(open(&c, b"TEST", 7, 0), Err(EnvelopeError::BadChecksum));
        let f = seal(b"TEST", ByteOrder::native(), 7, 2, b"payload");
        assert_eq!(open(&f, b"TEST", 7, 1), Err(EnvelopeError::BadFlags(2)));
    }
}
