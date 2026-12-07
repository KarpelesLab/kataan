//! HPACK header compression (RFC 7541): prefixed integers, string literals
//! with the canonical Huffman code, the static table, and a dynamic table
//! with size updates — an [`Encoder`] for the header blocks a session
//! sends and a [`Decoder`] for the ones it receives.

use alloc::collections::VecDeque;
use alloc::vec::Vec;

/// A decoding failure (a connection error of type `COMPRESSION_ERROR`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct HpackError;

/// The static table (RFC 7541 Appendix A), indices 1 to 61.
const STATIC: [(&str, &str); 61] = [
    (":authority", ""),
    (":method", "GET"),
    (":method", "POST"),
    (":path", "/"),
    (":path", "/index.html"),
    (":scheme", "http"),
    (":scheme", "https"),
    (":status", "200"),
    (":status", "204"),
    (":status", "206"),
    (":status", "304"),
    (":status", "400"),
    (":status", "404"),
    (":status", "500"),
    ("accept-charset", ""),
    ("accept-encoding", "gzip, deflate"),
    ("accept-language", ""),
    ("accept-ranges", ""),
    ("accept", ""),
    ("access-control-allow-origin", ""),
    ("age", ""),
    ("allow", ""),
    ("authorization", ""),
    ("cache-control", ""),
    ("content-disposition", ""),
    ("content-encoding", ""),
    ("content-language", ""),
    ("content-length", ""),
    ("content-location", ""),
    ("content-range", ""),
    ("content-type", ""),
    ("cookie", ""),
    ("date", ""),
    ("etag", ""),
    ("expect", ""),
    ("expires", ""),
    ("from", ""),
    ("host", ""),
    ("if-match", ""),
    ("if-modified-since", ""),
    ("if-none-match", ""),
    ("if-range", ""),
    ("if-unmodified-since", ""),
    ("last-modified", ""),
    ("link", ""),
    ("location", ""),
    ("max-forwards", ""),
    ("proxy-authenticate", ""),
    ("proxy-authorization", ""),
    ("range", ""),
    ("referer", ""),
    ("refresh", ""),
    ("retry-after", ""),
    ("server", ""),
    ("set-cookie", ""),
    ("strict-transport-security", ""),
    ("transfer-encoding", ""),
    ("user-agent", ""),
    ("vary", ""),
    ("via", ""),
    ("www-authenticate", ""),
];

/// The bit length of each symbol's Huffman code (RFC 7541 Appendix B),
/// symbols 0..=255 and EOS (256). The code is canonical: the codes are
/// assigned in order of (length, symbol), so the lengths determine them.
const HUFF_LEN: [u8; 257] = [
    13, 23, 28, 28, 28, 28, 28, 28, 28, 24, 30, 28, 28, 30, 28, 28, 28, 28, 28, 28, 28, 28, 30, 28,
    28, 28, 28, 28, 28, 28, 28, 28, 6, 10, 10, 12, 13, 6, 8, 11, 10, 10, 8, 11, 8, 6, 6, 6, 5, 5,
    5, 6, 6, 6, 6, 6, 6, 6, 7, 8, 15, 6, 12, 10, 13, 6, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7,
    7, 7, 7, 7, 7, 7, 7, 7, 8, 7, 8, 13, 19, 13, 14, 6, 15, 5, 6, 5, 6, 5, 6, 6, 6, 5, 7, 7, 6, 6,
    6, 5, 6, 7, 6, 5, 5, 6, 7, 7, 7, 7, 7, 15, 11, 14, 13, 28, 20, 22, 20, 20, 22, 22, 22, 23, 22,
    23, 23, 23, 23, 23, 24, 23, 24, 24, 22, 23, 24, 23, 23, 23, 23, 21, 22, 23, 22, 23, 23, 24, 22,
    21, 20, 22, 22, 23, 23, 21, 23, 22, 22, 24, 21, 22, 23, 23, 21, 21, 22, 21, 23, 22, 23, 23, 20,
    22, 22, 22, 23, 22, 22, 23, 26, 26, 20, 19, 22, 23, 22, 25, 26, 26, 26, 27, 27, 26, 24, 25, 19,
    21, 26, 27, 27, 26, 27, 24, 21, 21, 26, 26, 28, 27, 27, 27, 20, 24, 20, 21, 22, 21, 21, 23, 22,
    22, 25, 25, 24, 24, 26, 23, 26, 27, 26, 26, 27, 27, 27, 27, 27, 28, 27, 27, 27, 27, 27, 26, 30,
];

/// The longest code.
const MAX_LEN: usize = 30;

/// The canonical code tables derived from [`HUFF_LEN`].
struct Huffman {
    /// Each symbol's code (right-aligned in its length).
    code: [u32; 257],
    /// The symbols sorted by (length, symbol).
    sorted: [u16; 257],
    /// Per length: the first code of that length, and the index in
    /// `sorted` of its symbol; `count` codes of the length follow.
    first: [u32; MAX_LEN + 1],
    base: [u16; MAX_LEN + 1],
    count: [u16; MAX_LEN + 1],
}

const fn build_huffman() -> Huffman {
    let mut count = [0u16; MAX_LEN + 1];
    let mut i = 0;
    while i < 257 {
        count[HUFF_LEN[i] as usize] += 1;
        i += 1;
    }
    // The symbols in (length, symbol) order.
    let mut sorted = [0u16; 257];
    let mut base = [0u16; MAX_LEN + 1];
    let mut n = 0u16;
    let mut len = 1;
    while len <= MAX_LEN {
        base[len] = n;
        let mut s = 0;
        while s < 257 {
            if HUFF_LEN[s] as usize == len {
                sorted[n as usize] = s as u16;
                n += 1;
            }
            s += 1;
        }
        len += 1;
    }
    // Canonical assignment: each length's codes continue from the previous
    // length's, shifted left.
    let mut first = [0u32; MAX_LEN + 1];
    let mut next = 0u32;
    let mut len = 1;
    while len <= MAX_LEN {
        next <<= 1;
        first[len] = next;
        next += count[len] as u32;
        len += 1;
    }
    let mut code = [0u32; 257];
    let mut k = 0;
    while k < 257 {
        let s = sorted[k] as usize;
        let l = HUFF_LEN[s] as usize;
        code[s] = first[l] + (k as u32 - base[l] as u32);
        k += 1;
    }
    Huffman {
        code,
        sorted,
        first,
        base,
        count,
    }
}

static HUFF: Huffman = build_huffman();

/// The Huffman-encoded length of `s` in bytes.
fn huffman_len(s: &[u8]) -> usize {
    let bits: usize = s
        .iter()
        .map(|&b| usize::from(HUFF_LEN[usize::from(b)]))
        .sum();
    bits.div_ceil(8)
}

/// Appends the Huffman encoding of `s` (padded with EOS's leading ones).
fn huffman_encode(s: &[u8], out: &mut Vec<u8>) {
    let mut acc: u64 = 0;
    let mut nbits = 0u32;
    for &b in s {
        let len = u32::from(HUFF_LEN[usize::from(b)]);
        acc = (acc << len) | u64::from(HUFF.code[usize::from(b)]);
        nbits += len;
        while nbits >= 8 {
            nbits -= 8;
            out.push((acc >> nbits) as u8);
        }
        acc &= (1u64 << nbits) - 1;
    }
    if nbits > 0 {
        let pad = 8 - nbits;
        out.push(((acc << pad) as u8) | ((1u8 << pad) - 1));
    }
}

/// Decodes a Huffman-coded string. Padding longer than 7 bits, padding
/// that is not all ones, and an encoded EOS are errors (RFC 7541 §5.2).
fn huffman_decode(src: &[u8]) -> Result<Vec<u8>, HpackError> {
    let mut out = Vec::with_capacity(src.len() * 8 / 5);
    let mut code = 0u32;
    let mut len = 0usize;
    for &byte in src {
        for i in (0..8).rev() {
            code = (code << 1) | u32::from((byte >> i) & 1);
            len += 1;
            let off = code.wrapping_sub(HUFF.first[len]);
            if code >= HUFF.first[len] && off < u32::from(HUFF.count[len]) {
                let sym = HUFF.sorted[usize::from(HUFF.base[len]) + off as usize];
                if sym == 256 {
                    return Err(HpackError);
                }
                out.push(sym as u8);
                code = 0;
                len = 0;
            } else if len >= MAX_LEN {
                return Err(HpackError);
            }
        }
    }
    // The leftover bits are padding: at most 7, all ones.
    if len > 7 || code != (1u32 << len) - 1 {
        return Err(HpackError);
    }
    Ok(out)
}

/// Appends `value` as an integer with an `n`-bit prefix, the prefix's
/// other bits taken from `flags`.
fn encode_int(value: usize, n: u32, flags: u8, out: &mut Vec<u8>) {
    let max = (1usize << n) - 1;
    if value < max {
        out.push(flags | value as u8);
        return;
    }
    out.push(flags | max as u8);
    let mut v = value - max;
    while v >= 128 {
        out.push((v & 0x7f) as u8 | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

/// Reads an integer with an `n`-bit prefix at `*pos`.
fn decode_int(src: &[u8], pos: &mut usize, n: u32) -> Result<usize, HpackError> {
    let max = (1usize << n) - 1;
    let first = *src.get(*pos).ok_or(HpackError)?;
    *pos += 1;
    let mut v = usize::from(first) & max;
    if v < max {
        return Ok(v);
    }
    let mut shift = 0u32;
    loop {
        let b = *src.get(*pos).ok_or(HpackError)?;
        *pos += 1;
        // (Five continuation bytes are far beyond any length or index a
        // header block can carry.)
        if shift > 28 {
            return Err(HpackError);
        }
        v += usize::from(b & 0x7f) << shift;
        shift += 7;
        if b & 0x80 == 0 {
            return Ok(v);
        }
    }
}

/// Appends a string literal, Huffman-coded when that is shorter.
fn encode_str(s: &[u8], out: &mut Vec<u8>) {
    let h = huffman_len(s);
    if h < s.len() {
        encode_int(h, 7, 0x80, out);
        huffman_encode(s, out);
    } else {
        encode_int(s.len(), 7, 0, out);
        out.extend_from_slice(s);
    }
}

fn decode_str(src: &[u8], pos: &mut usize) -> Result<Vec<u8>, HpackError> {
    let huff = src.get(*pos).ok_or(HpackError)? & 0x80 != 0;
    let len = decode_int(src, pos, 7)?;
    let end = pos.checked_add(len).ok_or(HpackError)?;
    let raw = src.get(*pos..end).ok_or(HpackError)?;
    *pos = end;
    if huff {
        huffman_decode(raw)
    } else {
        Ok(raw.to_vec())
    }
}

/// A dynamic table: newest entry first.
#[derive(Debug, Default)]
struct Table {
    entries: VecDeque<(Vec<u8>, Vec<u8>)>,
    size: usize,
    max: usize,
}

fn entry_size(name: &[u8], value: &[u8]) -> usize {
    name.len() + value.len() + 32
}

impl Table {
    fn new(max: usize) -> Self {
        Table {
            entries: VecDeque::new(),
            size: 0,
            max,
        }
    }

    fn evict_to(&mut self, limit: usize) {
        while self.size > limit {
            match self.entries.pop_back() {
                Some((n, v)) => self.size -= entry_size(&n, &v),
                None => break,
            }
        }
    }

    fn set_max(&mut self, max: usize) {
        self.max = max;
        self.evict_to(max);
    }

    fn insert(&mut self, name: Vec<u8>, value: Vec<u8>) {
        let sz = entry_size(&name, &value);
        if sz > self.max {
            // (An entry larger than the table empties it.)
            self.entries.clear();
            self.size = 0;
            return;
        }
        self.evict_to(self.max - sz);
        self.size += sz;
        self.entries.push_front((name, value));
    }

    /// The entry at HPACK index `i` (1-based over static then dynamic).
    fn get(&self, i: usize) -> Option<(&[u8], &[u8])> {
        if i == 0 {
            return None;
        }
        if i <= STATIC.len() {
            let (n, v) = STATIC[i - 1];
            return Some((n.as_bytes(), v.as_bytes()));
        }
        self.entries
            .get(i - STATIC.len() - 1)
            .map(|(n, v)| (n.as_slice(), v.as_slice()))
    }
}

/// A decoded header field.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Field {
    pub(crate) name: Vec<u8>,
    pub(crate) value: Vec<u8>,
    /// Sent as never-indexed (`sensitive`).
    pub(crate) never_index: bool,
}

/// The receiving side's state: the dynamic table, bounded by the
/// `SETTINGS_HEADER_TABLE_SIZE` this endpoint advertised.
#[derive(Debug)]
pub(crate) struct Decoder {
    table: Table,
    /// The largest size the peer may set (our advertised setting).
    limit: usize,
}

impl Decoder {
    pub(crate) fn new(limit: usize) -> Self {
        Decoder {
            table: Table::new(limit),
            limit,
        }
    }

    /// Adopts a new advertised table size (once the peer acknowledged it).
    pub(crate) fn set_limit(&mut self, limit: usize) {
        self.limit = limit;
        if self.table.max > limit {
            self.table.set_max(limit);
        }
    }

    /// The dynamic table's current size in octets.
    pub(crate) fn table_size(&self) -> usize {
        self.table.size
    }

    /// Decodes a complete header block. `max_list` bounds the decoded list
    /// size (names + values + 32 per field) as a guard against blocks that
    /// expand without bound.
    pub(crate) fn decode(&mut self, src: &[u8], max_list: usize) -> Result<Vec<Field>, HpackError> {
        let mut out = Vec::new();
        let mut pos = 0;
        let mut list = 0usize;
        let mut fields_seen = false;
        while pos < src.len() {
            let b = src[pos];
            if b & 0x80 != 0 {
                // Indexed field.
                let i = decode_int(src, &mut pos, 7)?;
                let (n, v) = self.table.get(i).ok_or(HpackError)?;
                out.push(Field {
                    name: n.to_vec(),
                    value: v.to_vec(),
                    never_index: false,
                });
            } else if b & 0xe0 == 0x20 {
                // Dynamic table size update: only before the first field.
                if fields_seen {
                    return Err(HpackError);
                }
                let max = decode_int(src, &mut pos, 5)?;
                if max > self.limit {
                    return Err(HpackError);
                }
                self.table.set_max(max);
                continue;
            } else {
                // A literal: with incremental indexing (01), without (0000)
                // or never indexed (0001).
                let (prefix, index, never) = if b & 0x40 != 0 {
                    (6, true, false)
                } else {
                    (4, false, b & 0x10 != 0)
                };
                let i = decode_int(src, &mut pos, prefix)?;
                let name = if i == 0 {
                    decode_str(src, &mut pos)?
                } else {
                    self.table.get(i).ok_or(HpackError)?.0.to_vec()
                };
                let value = decode_str(src, &mut pos)?;
                if index {
                    self.table.insert(name.clone(), value.clone());
                }
                out.push(Field {
                    name,
                    value,
                    never_index: never,
                });
            }
            fields_seen = true;
            let f = out.last().expect("a field was pushed");
            list += entry_size(&f.name, &f.value);
            if list > max_list {
                return Err(HpackError);
            }
        }
        Ok(out)
    }
}

/// The sending side's state: the dynamic table, sized by the peer's
/// `SETTINGS_HEADER_TABLE_SIZE` (capped at our own limit).
#[derive(Debug)]
pub(crate) struct Encoder {
    table: Table,
    /// Our cap on the table size.
    cap: usize,
    /// The smallest and the final size set since the last block: each
    /// must be signalled at the start of the next one (RFC 7541 §4.2).
    pending: Option<(usize, usize)>,
}

/// Header values longer than this are not added to the dynamic table.
const MAX_INDEXED_VALUE: usize = 512;

impl Encoder {
    pub(crate) fn new(cap: usize) -> Self {
        Encoder {
            table: Table::new(cap.min(4096)),
            cap,
            pending: None,
        }
    }

    /// The peer's `SETTINGS_HEADER_TABLE_SIZE` changed.
    pub(crate) fn set_peer_limit(&mut self, limit: usize) {
        let size = limit.min(self.cap);
        if size == self.table.max && self.pending.is_none() {
            return;
        }
        self.table.set_max(size);
        self.pending = Some(match self.pending {
            Some((low, _)) => (low.min(size), size),
            None => (size, size),
        });
    }

    /// The dynamic table's current size in octets.
    pub(crate) fn table_size(&self) -> usize {
        self.table.size
    }

    /// Finds `(name, value)`: the index of an exact match, else of a name
    /// match (`exact` false), static entries first.
    fn find(&self, name: &[u8], value: &[u8]) -> Option<(usize, bool)> {
        let mut by_name = None;
        for (i, (n, v)) in STATIC.iter().enumerate() {
            if n.as_bytes() == name {
                if v.as_bytes() == value {
                    return Some((i + 1, true));
                }
                by_name.get_or_insert(i + 1);
            }
        }
        for (i, (n, v)) in self.table.entries.iter().enumerate() {
            if n.as_slice() == name {
                if v.as_slice() == value {
                    return Some((STATIC.len() + i + 1, true));
                }
                by_name.get_or_insert(STATIC.len() + i + 1);
            }
        }
        by_name.map(|i| (i, false))
    }

    /// Encodes one header block. A field with `never_index` is sent as a
    /// never-indexed literal (`sensitive`).
    pub(crate) fn encode<'a, I>(&mut self, fields: I, out: &mut Vec<u8>)
    where
        I: IntoIterator<Item = (&'a [u8], &'a [u8], bool)>,
    {
        if let Some((low, last)) = self.pending.take() {
            if low != last {
                encode_int(low, 5, 0x20, out);
            }
            encode_int(last, 5, 0x20, out);
        }
        for (name, value, never) in fields {
            let found = self.find(name, value);
            if never {
                match found {
                    Some((i, _)) => encode_int(i, 4, 0x10, out),
                    None => {
                        out.push(0x10);
                        encode_str(name, out);
                    }
                }
                encode_str(value, out);
                continue;
            }
            if let Some((i, true)) = found {
                encode_int(i, 7, 0x80, out);
                continue;
            }
            let index = value.len() <= MAX_INDEXED_VALUE
                && entry_size(name, value) <= self.table.max
                && !matches!(name, b":path" | b"content-length" | b"etag" | b"date");
            let (prefix, flags) = if index { (6, 0x40) } else { (4, 0x00) };
            match found {
                Some((i, _)) => encode_int(i, prefix, flags, out),
                None => {
                    out.push(flags);
                    encode_str(name, out);
                }
            }
            encode_str(value, out);
            if index {
                self.table.insert(name.to_vec(), value.to_vec());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::String;

    fn hex(s: &str) -> Vec<u8> {
        let s: String = s.chars().filter(|c| !c.is_whitespace()).collect();
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex"))
            .collect()
    }

    fn pairs(fields: &[Field]) -> Vec<(String, String)> {
        fields
            .iter()
            .map(|f| {
                (
                    String::from_utf8(f.name.clone()).expect("utf-8"),
                    String::from_utf8(f.value.clone()).expect("utf-8"),
                )
            })
            .collect()
    }

    fn owned(list: &[(&str, &str)]) -> Vec<(String, String)> {
        list.iter()
            .map(|(n, v)| (String::from(*n), String::from(*v)))
            .collect()
    }

    /// The table entries, newest first, and the table size.
    fn table(t: &Table) -> (Vec<(String, String)>, usize) {
        let e = t
            .entries
            .iter()
            .map(|(n, v)| {
                (
                    String::from_utf8(n.clone()).expect("utf-8"),
                    String::from_utf8(v.clone()).expect("utf-8"),
                )
            })
            .collect();
        (e, t.size)
    }

    #[test]
    fn integers_c1() {
        // C.1.1: 10 in a 5-bit prefix; C.1.2: 1337; C.1.3: 42 at 8 bits.
        let mut out = Vec::new();
        encode_int(10, 5, 0, &mut out);
        assert_eq!(out, [0x0a]);
        out.clear();
        encode_int(1337, 5, 0, &mut out);
        assert_eq!(out, [0x1f, 0x9a, 0x0a]);
        out.clear();
        encode_int(42, 8, 0, &mut out);
        assert_eq!(out, [0x2a]);
        let mut pos = 0;
        assert_eq!(decode_int(&[0x1f, 0x9a, 0x0a], &mut pos, 5), Ok(1337));
        assert_eq!(pos, 3);
        let mut pos = 0;
        assert_eq!(decode_int(&[0x1f, 0x9a], &mut pos, 5), Err(HpackError));
    }

    #[test]
    fn literal_fields_c2() {
        // C.2.1: literal with indexing.
        let mut d = Decoder::new(4096);
        let block = hex("400a 6375 7374 6f6d 2d6b 6579 0d63 7573 746f 6d2d 6865 6164 6572");
        let f = d.decode(&block, 1 << 16).expect("decodes");
        assert_eq!(pairs(&f), owned(&[("custom-key", "custom-header")]));
        assert_eq!(
            table(&d.table),
            (owned(&[("custom-key", "custom-header")]), 55)
        );
        // C.2.2: literal without indexing.
        let mut d = Decoder::new(4096);
        let f = d
            .decode(&hex("040c 2f73 616d 706c 652f 7061 7468"), 1 << 16)
            .expect("decodes");
        assert_eq!(pairs(&f), owned(&[(":path", "/sample/path")]));
        assert_eq!(d.table.size, 0);
        // C.2.3: never indexed.
        let mut d = Decoder::new(4096);
        let f = d
            .decode(&hex("1008 7061 7373 776f 7264 0673 6563 7265 74"), 1 << 16)
            .expect("decodes");
        assert_eq!(pairs(&f), owned(&[("password", "secret")]));
        assert!(f[0].never_index);
        assert_eq!(d.table.size, 0);
        // C.2.4: indexed.
        let mut d = Decoder::new(4096);
        let f = d.decode(&hex("82"), 1 << 16).expect("decodes");
        assert_eq!(pairs(&f), owned(&[(":method", "GET")]));
    }

    const C3: [&str; 3] = [
        "8286 8441 0f77 7777 2e65 7861 6d70 6c65 2e63 6f6d",
        "8286 84be 5808 6e6f 2d63 6163 6865",
        "8287 85bf 400a 6375 7374 6f6d 2d6b 6579 0c63 7573 746f 6d2d 7661 6c75 65",
    ];
    const C4: [&str; 3] = [
        "8286 8441 8cf1 e3c2 e5f2 3a6b a0ab 90f4 ff",
        "8286 84be 5886 a8eb 1064 9cbf",
        "8287 85bf 4088 25a8 49e9 5ba9 7d7f 8925 a849 e95b b8e8 b4bf",
    ];

    fn requests() -> [Vec<(String, String)>; 3] {
        [
            owned(&[
                (":method", "GET"),
                (":scheme", "http"),
                (":path", "/"),
                (":authority", "www.example.com"),
            ]),
            owned(&[
                (":method", "GET"),
                (":scheme", "http"),
                (":path", "/"),
                (":authority", "www.example.com"),
                ("cache-control", "no-cache"),
            ]),
            owned(&[
                (":method", "GET"),
                (":scheme", "https"),
                (":path", "/index.html"),
                (":authority", "www.example.com"),
                ("custom-key", "custom-value"),
            ]),
        ]
    }

    fn request_tables() -> [(Vec<(String, String)>, usize); 3] {
        [
            (owned(&[(":authority", "www.example.com")]), 57),
            (
                owned(&[
                    ("cache-control", "no-cache"),
                    (":authority", "www.example.com"),
                ]),
                110,
            ),
            (
                owned(&[
                    ("custom-key", "custom-value"),
                    ("cache-control", "no-cache"),
                    (":authority", "www.example.com"),
                ]),
                164,
            ),
        ]
    }

    #[test]
    fn requests_c3_and_c4() {
        for blocks in [C3, C4] {
            let mut d = Decoder::new(4096);
            for ((block, want), tab) in blocks.iter().zip(requests()).zip(request_tables()) {
                let f = d.decode(&hex(block), 1 << 16).expect("decodes");
                assert_eq!(pairs(&f), want);
                assert_eq!(table(&d.table), tab);
            }
        }
    }

    const C5: [&str; 3] = [
        "4803 3330 3258 0770 7269 7661 7465 611d 4d6f 6e2c 2032 3120 4f63 7420 3230 3133 \
         2032 303a 3133 3a32 3120 474d 546e 1768 7474 7073 3a2f 2f77 7777 2e65 7861 6d70 \
         6c65 2e63 6f6d",
        "4803 3330 37c1 c0bf",
        "88c1 611d 4d6f 6e2c 2032 3120 4f63 7420 3230 3133 2032 303a 3133 3a32 3220 474d \
         54c0 5a04 677a 6970 7738 666f 6f3d 4153 444a 4b48 514b 425a 584f 5157 454f 5049 \
         5541 5851 5745 4f49 553b 206d 6178 2d61 6765 3d33 3630 303b 2076 6572 7369 6f6e \
         3d31",
    ];
    const C6: [&str; 3] = [
        "4882 6402 5885 aec3 771a 4b61 96d0 7abe 9410 54d4 44a8 2005 9504 0b81 66e0 82a6 \
         2d1b ff6e 919d 29ad 1718 63c7 8f0b 97c8 e9ae 82ae 43d3",
        "4883 640e ffc1 c0bf",
        "88c1 6196 d07a be94 1054 d444 a820 0595 040b 8166 e084 a62d 1bff c05a 839b d9ab \
         77ad 94e7 821d d7f2 e6c7 b335 dfdf cd5b 3960 d5af 2708 7f36 72c1 ab27 0fb5 291f \
         9587 3160 65c0 03ed 4ee5 b106 3d50 07",
    ];

    fn responses() -> [Vec<(String, String)>; 3] {
        [
            owned(&[
                (":status", "302"),
                ("cache-control", "private"),
                ("date", "Mon, 21 Oct 2013 20:13:21 GMT"),
                ("location", "https://www.example.com"),
            ]),
            owned(&[
                (":status", "307"),
                ("cache-control", "private"),
                ("date", "Mon, 21 Oct 2013 20:13:21 GMT"),
                ("location", "https://www.example.com"),
            ]),
            owned(&[
                (":status", "200"),
                ("cache-control", "private"),
                ("date", "Mon, 21 Oct 2013 20:13:22 GMT"),
                ("location", "https://www.example.com"),
                ("content-encoding", "gzip"),
                (
                    "set-cookie",
                    "foo=ASDJKHQKBZXOQWEOPIUAXQWEOIU; max-age=3600; version=1",
                ),
            ]),
        ]
    }

    fn response_tables() -> [(Vec<(String, String)>, usize); 3] {
        [
            (
                owned(&[
                    ("location", "https://www.example.com"),
                    ("date", "Mon, 21 Oct 2013 20:13:21 GMT"),
                    ("cache-control", "private"),
                    (":status", "302"),
                ]),
                222,
            ),
            (
                owned(&[
                    (":status", "307"),
                    ("location", "https://www.example.com"),
                    ("date", "Mon, 21 Oct 2013 20:13:21 GMT"),
                    ("cache-control", "private"),
                ]),
                222,
            ),
            (
                owned(&[
                    (
                        "set-cookie",
                        "foo=ASDJKHQKBZXOQWEOPIUAXQWEOIU; max-age=3600; version=1",
                    ),
                    ("content-encoding", "gzip"),
                    ("date", "Mon, 21 Oct 2013 20:13:22 GMT"),
                ]),
                215,
            ),
        ]
    }

    #[test]
    fn responses_c5_and_c6_with_eviction() {
        for blocks in [C5, C6] {
            let mut d = Decoder::new(256);
            for ((block, want), tab) in blocks.iter().zip(responses()).zip(response_tables()) {
                let f = d.decode(&hex(block), 1 << 16).expect("decodes");
                assert_eq!(pairs(&f), want);
                assert_eq!(table(&d.table), tab);
            }
        }
    }

    #[test]
    fn huffman_round_trip_and_c4_strings() {
        let mut out = Vec::new();
        huffman_encode(b"www.example.com", &mut out);
        assert_eq!(out, hex("f1e3 c2e5 f23a 6ba0 ab90 f4ff"));
        out.clear();
        huffman_encode(b"no-cache", &mut out);
        assert_eq!(out, hex("a8eb 1064 9cbf"));
        let all: Vec<u8> = (0..=255u8).chain(0..=255u8).collect();
        out.clear();
        huffman_encode(&all, &mut out);
        assert_eq!(out.len(), huffman_len(&all));
        assert_eq!(huffman_decode(&out), Ok(all));
        // Padding longer than 7 bits, or not ones, is an error.
        assert_eq!(huffman_decode(&[0xff, 0xff]), Err(HpackError));
        assert_eq!(huffman_decode(&[0x07]), Ok(alloc::vec![b'0']));
        assert_eq!(huffman_decode(&[0x00]), Err(HpackError));
        assert_eq!(huffman_decode(&[0x02]), Err(HpackError));
    }

    #[test]
    fn encoder_round_trips_through_decoder() {
        let mut e = Encoder::new(4096);
        let mut d = Decoder::new(4096);
        for req in requests().iter().chain(responses().iter()) {
            let mut block = Vec::new();
            e.encode(
                req.iter()
                    .map(|(n, v)| (n.as_bytes(), v.as_bytes(), n == "set-cookie")),
                &mut block,
            );
            let f = d.decode(&block, 1 << 16).expect("decodes");
            assert_eq!(&pairs(&f), req);
            assert_eq!(e.table_size(), d.table_size());
        }
        // A second identical block is all indexed references.
        let mut block = Vec::new();
        let r = &requests()[2];
        e.encode(
            r.iter().map(|(n, v)| (n.as_bytes(), v.as_bytes(), false)),
            &mut block,
        );
        assert_eq!(block.len(), r.len());
    }

    #[test]
    fn table_size_updates() {
        let mut e = Encoder::new(4096);
        let mut d = Decoder::new(4096);
        let fields = [(&b"x-a"[..], &b"1"[..], false)];
        let mut block = Vec::new();
        e.encode(fields, &mut block);
        d.decode(&block, 1 << 16).expect("decodes");
        assert_eq!(d.table_size(), 36);
        // Shrinking to 0 then growing: both sizes are signalled.
        e.set_peer_limit(0);
        e.set_peer_limit(100);
        block.clear();
        e.encode(fields, &mut block);
        assert_eq!(&block[..2], &[0x20, 0x3f]);
        d.decode(&block, 1 << 16).expect("decodes");
        assert_eq!(d.table_size(), 36);
        // An update above the advertised limit, or after a field, fails.
        let mut d = Decoder::new(100);
        assert_eq!(d.decode(&[0x3f, 0xe1, 0x1f], 1 << 16), Err(HpackError));
        assert_eq!(d.decode(&[0x82, 0x20], 1 << 16), Err(HpackError));
        // An index past the tables fails.
        assert_eq!(d.decode(&[0xbe], 1 << 16), Err(HpackError));
    }
}
