//! Relocation-free tables of string slices.
//!
//! A `static` table of `&'static str` (or of tuples holding them) is an array
//! of pointers. In a position-independent executable each pointer is a
//! relative relocation that the dynamic loader applies on every start, writing
//! to (and so privately copying) every page of the table, whether or not the
//! program ever reads it. The tables here hold the same strings as **one**
//! concatenated `&'static str` plus `u32` end offsets, built at compile time
//! from the original literal list, so a table costs one relocation and its
//! offsets stay in shared, read-only pages until something reads them.
//!
//! `str_table!`, `pair_table!` and `keyed_table!` (crate-internal macros) take the literal list
//! a plain `static` would have held and define the packed `static` (the list
//! itself is a `const`, used only by the compile-time builders, so it emits
//! nothing):
//!
//! ```ignore
//! crate::strtab::pair_table! {
//!     /// IANA links, sorted by key.
//!     static TZ_LINKS = [("Africa/Accra", "Africa/Abidjan"), /* … */];
//! }
//! ```

/// The strings of a list, in order (see the [module docs](self)).
#[derive(Debug)]
pub struct StrTable<const N: usize> {
    blob: &'static str,
    ends: [u32; N],
}

/// `(key, value)` string pairs, in order (see the [module docs](self)).
#[derive(Debug)]
pub struct PairTable<const N: usize> {
    blob: &'static str,
    /// Per pair, where its key ends and where its value ends (the value
    /// starts where the key ends; the key where the previous value ends).
    ends: [(u32, u32); N],
}

/// `(key, value)` pairs with a string key and a plain `Copy` value, in order
/// (see the [module docs](self)).
#[derive(Debug)]
pub struct KeyedTable<T: 'static, const N: usize> {
    blob: &'static str,
    ends: [u32; N],
    values: [T; N],
}

impl<const N: usize> StrTable<N> {
    #[doc(hidden)]
    #[must_use]
    pub const fn from_parts(blob: &'static str, ends: [u32; N]) -> Self {
        StrTable { blob, ends }
    }

    /// The number of strings.
    #[must_use]
    pub const fn len(&self) -> usize {
        N
    }

    /// Whether the table is empty.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        N == 0
    }

    /// String `i`.
    ///
    /// # Panics
    /// If `i >= len()`.
    #[must_use]
    pub fn get(&self, i: usize) -> &'static str {
        let start = if i == 0 { 0 } else { self.ends[i - 1] as usize };
        let blob: &'static str = self.blob;
        &blob[start..self.ends[i] as usize]
    }

    /// The strings, in order.
    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &'static str> + ExactSizeIterator + '_ {
        (0..N).map(|i| self.get(i))
    }

    /// Whether `s` is one of the strings (a linear scan).
    #[must_use]
    pub fn contains(&self, s: &str) -> bool {
        self.iter().any(|t| t == s)
    }

    /// Binary search for `s` in a table sorted by byte order.
    ///
    /// # Errors
    /// Where `s` would be inserted, when it is absent.
    pub fn binary_search(&self, s: &str) -> Result<usize, usize> {
        bisect(N, |i| self.get(i).cmp(s))
    }
}

impl<const N: usize> PairTable<N> {
    #[doc(hidden)]
    #[must_use]
    pub const fn from_parts(blob: &'static str, ends: [(u32, u32); N]) -> Self {
        PairTable { blob, ends }
    }

    /// The number of pairs.
    #[must_use]
    pub const fn len(&self) -> usize {
        N
    }

    /// Whether the table is empty.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        N == 0
    }

    /// Pair `i`.
    ///
    /// # Panics
    /// If `i >= len()`.
    #[must_use]
    pub fn get(&self, i: usize) -> (&'static str, &'static str) {
        let start = if i == 0 {
            0
        } else {
            self.ends[i - 1].1 as usize
        };
        let (k, v) = self.ends[i];
        let blob: &'static str = self.blob;
        (&blob[start..k as usize], &blob[k as usize..v as usize])
    }

    /// The pairs, in order.
    pub fn iter(
        &self,
    ) -> impl DoubleEndedIterator<Item = (&'static str, &'static str)> + ExactSizeIterator + '_
    {
        (0..N).map(|i| self.get(i))
    }

    /// Binary search for `key` in a table sorted by key (byte order).
    ///
    /// # Errors
    /// Where `key` would be inserted, when it is absent.
    pub fn binary_search(&self, key: &str) -> Result<usize, usize> {
        bisect(N, |i| self.get(i).0.cmp(key))
    }

    /// The value of `key` in a table sorted by key.
    #[must_use]
    pub fn lookup(&self, key: &str) -> Option<&'static str> {
        self.binary_search(key).ok().map(|i| self.get(i).1)
    }
}

impl<T: Copy + 'static, const N: usize> KeyedTable<T, N> {
    #[doc(hidden)]
    #[must_use]
    pub const fn from_parts(blob: &'static str, ends: [u32; N], values: [T; N]) -> Self {
        KeyedTable { blob, ends, values }
    }

    /// The number of pairs.
    #[must_use]
    pub const fn len(&self) -> usize {
        N
    }

    /// Whether the table is empty.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        N == 0
    }

    /// Pair `i`.
    ///
    /// # Panics
    /// If `i >= len()`.
    #[must_use]
    pub fn get(&self, i: usize) -> (&'static str, T) {
        let start = if i == 0 { 0 } else { self.ends[i - 1] as usize };
        let blob: &'static str = self.blob;
        (&blob[start..self.ends[i] as usize], self.values[i])
    }

    /// The pairs, in order.
    pub fn iter(
        &self,
    ) -> impl DoubleEndedIterator<Item = (&'static str, T)> + ExactSizeIterator + '_ {
        (0..N).map(|i| self.get(i))
    }

    /// The value of the first pair whose key is `key` (a linear scan).
    #[must_use]
    pub fn find(&self, key: &str) -> Option<T> {
        self.iter().find(|(k, _)| *k == key).map(|(_, v)| v)
    }
}

/// Binary search over `0..n` with `cmp(i)` ordering element `i` against the
/// target.
fn bisect(n: usize, cmp: impl Fn(usize) -> core::cmp::Ordering) -> Result<usize, usize> {
    let (mut lo, mut hi) = (0, n);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        match cmp(mid) {
            core::cmp::Ordering::Less => lo = mid + 1,
            core::cmp::Ordering::Greater => hi = mid,
            core::cmp::Ordering::Equal => return Ok(mid),
        }
    }
    Err(lo)
}

// ---------------------------------------------------------------------------
// Compile-time builders (used by the macros; `const fn` so the literal lists
// are consumed by the compiler and never reach the binary).
// ---------------------------------------------------------------------------

/// Copies `s` into `out` at `at`; returns the end.
const fn put(out: &mut [u8], at: usize, s: &str) -> usize {
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        out[at + i] = b[i];
        i += 1;
    }
    at + b.len()
}

/// An end offset as stored.
const fn end(at: usize) -> u32 {
    assert!(at <= u32::MAX as usize, "string table too large");
    at as u32
}

#[doc(hidden)]
#[must_use]
pub const fn str_bytes_len(src: &[&str]) -> usize {
    let mut n = 0;
    let mut i = 0;
    while i < src.len() {
        n += src[i].len();
        i += 1;
    }
    n
}

#[doc(hidden)]
#[must_use]
pub const fn str_bytes<const B: usize>(src: &[&str]) -> [u8; B] {
    let mut out = [0u8; B];
    let mut at = 0;
    let mut i = 0;
    while i < src.len() {
        at = put(&mut out, at, src[i]);
        i += 1;
    }
    out
}

#[doc(hidden)]
#[must_use]
pub const fn str_ends<const N: usize>(src: &[&str]) -> [u32; N] {
    let mut out = [0u32; N];
    let mut at = 0;
    let mut i = 0;
    while i < N {
        at += src[i].len();
        out[i] = end(at);
        i += 1;
    }
    out
}

#[doc(hidden)]
#[must_use]
pub const fn pair_bytes_len(src: &[(&str, &str)]) -> usize {
    let mut n = 0;
    let mut i = 0;
    while i < src.len() {
        n += src[i].0.len() + src[i].1.len();
        i += 1;
    }
    n
}

#[doc(hidden)]
#[must_use]
pub const fn pair_bytes<const B: usize>(src: &[(&str, &str)]) -> [u8; B] {
    let mut out = [0u8; B];
    let mut at = 0;
    let mut i = 0;
    while i < src.len() {
        at = put(&mut out, at, src[i].0);
        at = put(&mut out, at, src[i].1);
        i += 1;
    }
    out
}

#[doc(hidden)]
#[must_use]
pub const fn pair_ends<const N: usize>(src: &[(&str, &str)]) -> [(u32, u32); N] {
    let mut out = [(0u32, 0u32); N];
    let mut at = 0;
    let mut i = 0;
    while i < N {
        at += src[i].0.len();
        let k = end(at);
        at += src[i].1.len();
        out[i] = (k, end(at));
        i += 1;
    }
    out
}

#[doc(hidden)]
#[must_use]
pub const fn keyed_bytes_len<T: Copy>(src: &[(&str, T)]) -> usize {
    let mut n = 0;
    let mut i = 0;
    while i < src.len() {
        n += src[i].0.len();
        i += 1;
    }
    n
}

#[doc(hidden)]
#[must_use]
pub const fn keyed_bytes<T: Copy, const B: usize>(src: &[(&str, T)]) -> [u8; B] {
    let mut out = [0u8; B];
    let mut at = 0;
    let mut i = 0;
    while i < src.len() {
        at = put(&mut out, at, src[i].0);
        i += 1;
    }
    out
}

#[doc(hidden)]
#[must_use]
pub const fn keyed_ends<T: Copy, const N: usize>(src: &[(&str, T)]) -> [u32; N] {
    let mut out = [0u32; N];
    let mut at = 0;
    let mut i = 0;
    while i < N {
        at += src[i].0.len();
        out[i] = end(at);
        i += 1;
    }
    out
}

#[doc(hidden)]
#[must_use]
pub const fn keyed_values<T: Copy, const N: usize>(src: &[(&str, T)], fill: T) -> [T; N] {
    let mut out = [fill; N];
    let mut i = 0;
    while i < N {
        out[i] = src[i].1;
        i += 1;
    }
    out
}

/// The packed bytes as a `&'static str` (they are whole UTF-8 strings laid
/// end to end, so this never fails).
#[doc(hidden)]
#[must_use]
pub const fn as_str(bytes: &'static [u8]) -> &'static str {
    match core::str::from_utf8(bytes) {
        Ok(s) => s,
        Err(_) => panic!("string table is not UTF-8"),
    }
}

/// Defines a packed [`StrTable`] `static` from a list of string literals:
/// `str_table! { pub(crate) static NAMES = ["a", "b"]; }`.
macro_rules! str_table {
    ($(#[$m:meta])* $vis:vis static $name:ident = [$($s:expr),* $(,)?];) => {
        $(#[$m])*
        $vis static $name: $crate::strtab::StrTable<{ <[&str]>::len(&[$($s),*]) }> = {
            const SRC: &[&str] = &[$($s),*];
            const B: usize = $crate::strtab::str_bytes_len(SRC);
            const BYTES: [u8; B] = $crate::strtab::str_bytes::<B>(SRC);
            $crate::strtab::StrTable::from_parts(
                $crate::strtab::as_str(&BYTES),
                $crate::strtab::str_ends::<{ SRC.len() }>(SRC),
            )
        };
    };
}

/// Defines a packed [`PairTable`] `static` from a list of `(&str, &str)`
/// literals: `pair_table! { static LINKS = [("a", "b")]; }`.
macro_rules! pair_table {
    ($(#[$m:meta])* $vis:vis static $name:ident = [$(($k:expr, $v:expr $(,)?)),* $(,)?];) => {
        $(#[$m])*
        $vis static $name: $crate::strtab::PairTable<{ <[(&str, &str)]>::len(&[$(($k, $v)),*]) }> = {
            const SRC: &[(&str, &str)] = &[$(($k, $v)),*];
            const B: usize = $crate::strtab::pair_bytes_len(SRC);
            const BYTES: [u8; B] = $crate::strtab::pair_bytes::<B>(SRC);
            $crate::strtab::PairTable::from_parts(
                $crate::strtab::as_str(&BYTES),
                $crate::strtab::pair_ends::<{ SRC.len() }>(SRC),
            )
        };
    };
}

/// Defines a packed [`KeyedTable`] `static` from a list of `(&str, T)`
/// literals: `keyed_table! { static OPS: u32 = [("nop", 1)]; }`.
macro_rules! keyed_table {
    ($(#[$m:meta])* $vis:vis static $name:ident : $t:ty = [$(($k:expr, $v:expr $(,)?)),+ $(,)?];) => {
        $(#[$m])*
        $vis static $name: $crate::strtab::KeyedTable<$t, { <[(&str, $t)]>::len(&[$(($k, $v)),+]) }> = {
            const SRC: &[(&str, $t)] = &[$(($k, $v)),+];
            const B: usize = $crate::strtab::keyed_bytes_len(SRC);
            const BYTES: [u8; B] = $crate::strtab::keyed_bytes::<$t, B>(SRC);
            $crate::strtab::KeyedTable::from_parts(
                $crate::strtab::as_str(&BYTES),
                $crate::strtab::keyed_ends::<$t, { SRC.len() }>(SRC),
                $crate::strtab::keyed_values::<$t, { SRC.len() }>(SRC, SRC[0].1),
            )
        };
    };
}

pub(crate) use {keyed_table, pair_table, str_table};

#[cfg(test)]
mod tests {
    str_table! {
        static NAMES = ["", "alpha", "β", "gamma", ""];
    }
    pair_table! {
        static PAIRS = [("a", "x"), ("bb", ""), ("c", "zzz")];
    }
    keyed_table! {
        static KEYED: u16 = [("one", 1), ("two", 2), ("three", 3)];
    }

    #[test]
    fn str_table_round_trips() {
        let want = ["", "alpha", "β", "gamma", ""];
        assert_eq!(NAMES.len(), want.len());
        assert!(NAMES.iter().eq(want.iter().copied()));
        assert!(NAMES.contains("β"));
        assert!(!NAMES.contains("delta"));
    }

    #[test]
    fn pair_table_round_trips_and_searches() {
        assert_eq!(PAIRS.len(), 3);
        assert_eq!(PAIRS.get(1), ("bb", ""));
        assert_eq!(PAIRS.lookup("c"), Some("zzz"));
        assert_eq!(PAIRS.lookup("a"), Some("x"));
        assert_eq!(PAIRS.lookup("b"), None);
        assert_eq!(PAIRS.binary_search("d"), Err(3));
    }

    #[test]
    fn keyed_table_round_trips() {
        assert_eq!(KEYED.find("two"), Some(2));
        assert_eq!(KEYED.find("four"), None);
        assert!(KEYED.iter().map(|(_, v)| v).eq([1, 2, 3]));
    }
}
