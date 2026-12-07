//! Source maps (revision 3) for stack traces, as Node's
//! `--enable-source-maps` reads them: a script's last `//# sourceMappingURL=`
//! comment names its map (a file next to it, or an inline `data:` URL), and
//! each frame's generated position maps to the original file, line and
//! column of the nearest mapping at or before it.
//!
//! Only what a stack trace needs is read: `sources`, `sourceRoot`,
//! `mappings` (Base64 VLQ), `sourcesContent` (an uncaught error's original
//! line) and an index map's `sections`. Pure, safe `alloc`-only Rust; reading the files
//! is the host's.

use alloc::string::String;
use alloc::vec::Vec;

/// One mapping: `(generated line, generated column, source, original line,
/// original column)`, all 0-based.
type Entry = (u32, u32, u32, u32, u32);

/// A parsed source map: its sources (joined with `sourceRoot`, not yet
/// resolved against the map's location) and its mappings, sorted by
/// generated position.
#[derive(Clone, Debug, Default)]
pub struct SourceMap {
    sources: Vec<String>,
    /// Each source's `sourcesContent` text (empty: none).
    contents: Vec<String>,
    /// Its mappings ([`Entry`]).
    entries: Vec<Entry>,
}

impl SourceMap {
    /// The map in the JSON text `json` (`None` when it is not a revision 3
    /// map this reads). An index map's `sections` are flattened into one
    /// map (a section in the `url` form, which names a map to fetch, is left
    /// out: see [`Self::parse_with`]).
    #[must_use]
    pub fn parse(json: &str) -> Option<Self> {
        Self::parse_with(json, &mut |_| None)
    }

    /// [`Self::parse`], the map a section of an index map names by `url`
    /// read as `fetch(url)` gives its text (the URL as written: relative to
    /// the index map). Its sources are relative to it, as written to its
    /// own `sourceRoot`.
    #[must_use]
    pub fn parse_with(json: &str, fetch: &mut dyn FnMut(&str) -> Option<String>) -> Option<Self> {
        let mut r = Reader {
            s: json.as_bytes(),
            i: 0,
        };
        r.ws();
        Self::read(&mut r, 0, fetch)
    }

    /// The map object at `r` (`depth`: how many index maps enclose it).
    fn read(
        r: &mut Reader<'_>,
        depth: u32,
        fetch: &mut dyn FnMut(&str) -> Option<String>,
    ) -> Option<Self> {
        let mut sources = Vec::new();
        let mut contents = Vec::new();
        let mut root = String::new();
        let mut mappings = None;
        let mut sections: Option<Self> = None;
        r.eat(b'{')?;
        loop {
            r.ws();
            if r.eat(b'}').is_some() {
                break;
            }
            let key = r.string()?;
            r.ws();
            r.eat(b':')?;
            r.ws();
            match key.as_str() {
                "sources" => sources = r.strings()?,
                "sourcesContent" => contents = r.strings()?,
                "sourceRoot" if r.peek() == Some(b'"') => root = r.string()?,
                "mappings" => mappings = Some(r.string()?),
                // (Index maps nest only as deep as anyone writes them.)
                "sections" if depth < 4 => {
                    sections = Some(Self::read_sections(r, depth, fetch)?);
                }
                _ => r.skip_value()?,
            }
            r.ws();
            let _ = r.eat(b',');
        }
        if let Some(m) = sections {
            return Some(m);
        }
        if !root.is_empty() {
            if !root.ends_with('/') {
                root.push('/');
            }
            for s in &mut sources {
                if !s.is_empty() && !is_absolute(s) {
                    s.insert_str(0, &root);
                }
            }
        }
        let entries = decode_mappings(&mappings?)?;
        contents.resize(sources.len(), String::new());
        Some(Self {
            sources,
            contents,
            entries,
        })
    }

    /// An index map's `sections` array at `r`, flattened: each section's
    /// mappings moved by its `offset` (its column only on its first line)
    /// and its source indices past the earlier sections'. A section's map
    /// is inline (`map`) or named by `url` (fetched; one that cannot be read
    /// maps nothing).
    fn read_sections(
        r: &mut Reader<'_>,
        depth: u32,
        fetch: &mut dyn FnMut(&str) -> Option<String>,
    ) -> Option<Self> {
        let mut out = Self::default();
        r.eat(b'[')?;
        loop {
            r.ws();
            if r.eat(b']').is_some() {
                break;
            }
            r.eat(b'{')?;
            let (mut line, mut col) = (0u32, 0u32);
            let mut map = None;
            loop {
                r.ws();
                if r.eat(b'}').is_some() {
                    break;
                }
                let key = r.string()?;
                r.ws();
                r.eat(b':')?;
                r.ws();
                match key.as_str() {
                    "offset" => {
                        r.eat(b'{')?;
                        loop {
                            r.ws();
                            if r.eat(b'}').is_some() {
                                break;
                            }
                            let k = r.string()?;
                            r.ws();
                            r.eat(b':')?;
                            r.ws();
                            let v = r.uint()?;
                            match k.as_str() {
                                "line" => line = v,
                                "column" => col = v,
                                _ => {}
                            }
                            r.ws();
                            let _ = r.eat(b',');
                        }
                    }
                    "map" => map = Some(Self::read(r, depth + 1, fetch)?),
                    "url" => {
                        let url = r.string()?;
                        map = fetch(&url)
                            .and_then(|text| {
                                let mut sub = Reader {
                                    s: text.as_bytes(),
                                    i: 0,
                                };
                                sub.ws();
                                // (Its own sections' URLs are not followed.)
                                Self::read(&mut sub, depth + 1, &mut |_| None)
                            })
                            .map(|mut m| {
                                for s in &mut m.sources {
                                    if s.is_empty() || is_absolute(s) {
                                        continue;
                                    }
                                    // (A relative URL stays relative to the
                                    // index map, its `..` folded.)
                                    *s = if is_absolute(&url) {
                                        resolve(&url, s)
                                    } else {
                                        let r = resolve(&alloc::format!("/{url}"), s);
                                        String::from(r.strip_prefix('/').unwrap_or(&r))
                                    };
                                }
                                m
                            });
                    }
                    _ => r.skip_value()?,
                }
                r.ws();
                let _ = r.eat(b',');
            }
            if let Some(m) = map {
                let base = u32::try_from(out.sources.len()).ok()?;
                out.entries
                    .extend(m.entries.iter().map(|&(l, c, s, ol, oc)| {
                        let c = if l == 0 { c.saturating_add(col) } else { c };
                        (l.saturating_add(line), c, s.saturating_add(base), ol, oc)
                    }));
                out.sources.extend(m.sources);
                out.contents.extend(m.contents);
            }
            r.ws();
            let _ = r.eat(b',');
        }
        out.entries.sort_by_key(|&(l, c, ..)| (l, c));
        Some(out)
    }

    /// Its sources' names (joined with `sourceRoot`).
    pub fn sources(&self) -> impl Iterator<Item = &str> {
        self.sources.iter().map(String::as_str)
    }

    /// The `sourcesContent` text of the source named `name` (as
    /// [`Self::lookup`] gives it), when the map carries it.
    #[must_use]
    pub fn content_of(&self, name: &str) -> Option<&str> {
        let i = self.sources.iter().position(|s| s == name)?;
        self.contents
            .get(i)
            .map(String::as_str)
            .filter(|c| !c.is_empty())
    }

    /// The original `(source, line, column)` (0-based) of generated
    /// position `(line, col)` (0-based): the nearest mapping at or before
    /// it that names a source.
    #[must_use]
    pub fn lookup(&self, line: u32, col: u32) -> Option<(&str, u32, u32)> {
        let n = self
            .entries
            .partition_point(|&(l, c, ..)| (l, c) <= (line, col));
        let &(_, _, s, ol, oc) = self.entries.get(n.checked_sub(1)?)?;
        Some((self.sources.get(s as usize)?.as_str(), ol, oc))
    }
}

/// Decodes a `mappings` string into sorted entries (`None` when malformed).
fn decode_mappings(m: &str) -> Option<Vec<Entry>> {
    let mut out = Vec::new();
    let (mut src, mut ol, mut oc) = (0i64, 0i64, 0i64);
    for (line, group) in m.split(';').enumerate() {
        let mut gc = 0i64;
        for seg in group.split(',').filter(|s| !s.is_empty()) {
            let mut f = [0i64; 5];
            let mut n = 0;
            let mut bytes = seg.bytes();
            while n < 5 {
                match vlq(&mut bytes)? {
                    Some(v) => {
                        f[n] = v;
                        n += 1;
                    }
                    None => break,
                }
            }
            gc += f[0];
            // (A one-field segment maps to nothing.)
            if n >= 4 {
                src += f[1];
                ol += f[2];
                oc += f[3];
                let u = |v: i64| u32::try_from(v).ok();
                out.push((u32::try_from(line).ok()?, u(gc)?, u(src)?, u(ol)?, u(oc)?));
            }
        }
    }
    // (Generated columns ascend within a line in a well-formed map.)
    out.sort_by_key(|&(l, c, ..)| (l, c));
    Some(out)
}

/// The next Base64 VLQ value of `bytes` (`Some(None)` at their end).
fn vlq(bytes: &mut core::str::Bytes<'_>) -> Option<Option<i64>> {
    let mut v: i64 = 0;
    let mut shift = 0;
    loop {
        let Some(b) = bytes.next() else {
            return if shift == 0 { Some(None) } else { None };
        };
        let d = i64::from(b64(b)?);
        if shift > 60 {
            return None;
        }
        v |= (d & 31) << shift;
        shift += 5;
        if d & 32 == 0 {
            let neg = v & 1 != 0;
            v >>= 1;
            return Some(Some(if neg { -v } else { v }));
        }
    }
}

/// The value of a Base64 digit.
fn b64(b: u8) -> Option<u8> {
    Some(match b {
        b'A'..=b'Z' => b - b'A',
        b'a'..=b'z' => b - b'a' + 26,
        b'0'..=b'9' => b - b'0' + 52,
        b'+' | b'-' => 62,
        b'/' | b'_' => 63,
        _ => return None,
    })
}

/// The URL of the map a script's text names: its last
/// `//# sourceMappingURL=` (or legacy `//@`) comment line.
#[must_use]
pub fn mapping_url(source: &str) -> Option<&str> {
    source.lines().rev().take(32).find_map(|l| {
        let l = l.trim();
        let rest = l
            .strip_prefix("//# sourceMappingURL=")
            .or_else(|| l.strip_prefix("//@ sourceMappingURL="))?;
        let url = rest.split_whitespace().next()?;
        (!url.is_empty()).then_some(url)
    })
}

/// The JSON text of an inline `data:` URL map (`data:application/json;
/// base64,…` or percent-encoded), `None` for any other URL.
#[must_use]
pub fn data_url_text(url: &str) -> Option<String> {
    let rest = url.strip_prefix("data:")?;
    let (meta, payload) = rest.split_once(',')?;
    let bytes = if meta.split(';').any(|p| p == "base64") {
        base64(payload)?
    } else {
        percent_decode(payload)
    };
    String::from_utf8(bytes).ok()
}

/// Standard Base64 (padding optional).
fn base64(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let mut acc = 0u32;
    let mut bits = 0;
    for b in s.bytes().filter(|&b| b != b'=' && !b.is_ascii_whitespace()) {
        acc = (acc << 6) | u32::from(b64(b)?);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

fn percent_decode(s: &str) -> Vec<u8> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && let Some(v) = s
                .get(i + 1..i + 3)
                .and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(v);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    out
}

/// The local path a `file://` URL names (percent-decoded; a drive-letter
/// URL, `file:///C:/x/y`, is the Windows path `C:\x\y`, as Node's
/// `fileURLToPath` gives it there); any other name as is.
#[must_use]
pub fn file_path(name: &str) -> String {
    let Some(p) = name.strip_prefix("file://") else {
        return String::from(name);
    };
    let s = String::from_utf8_lossy(&percent_decode(p)).into_owned();
    let b = s.as_bytes();
    if b.len() > 2 && b[0] == b'/' && b[2] == b':' && b[1].is_ascii_alphabetic() {
        return s[1..].replace('/', "\\");
    }
    s
}

/// Whether `p` is an absolute path or a URL (not resolved against a base).
fn is_absolute(p: &str) -> bool {
    let b = p.as_bytes();
    p.starts_with('/')
        || p.starts_with('\\')
        || p.contains("://")
        || p.starts_with("data:")
        || (b.len() > 2 && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/'))
}

/// `rel` resolved against the location `base` (a path or a `file://` URL
/// of a file): beside it unless absolute, with `.` and `..` folded.
#[must_use]
pub fn resolve(base: &str, rel: &str) -> String {
    if let Some(p) = rel.strip_prefix("file://") {
        return if base.starts_with("file://") {
            String::from(rel)
        } else {
            String::from(p)
        };
    }
    if is_absolute(rel) {
        return String::from(rel);
    }
    let sep = if base.contains('\\') && !base.starts_with("file://") {
        '\\'
    } else {
        '/'
    };
    let dir = base.rfind(['/', '\\']).map_or("", |i| &base[..i]);
    let mut parts: Vec<&str> = dir.split(['/', '\\']).collect();
    for seg in rel.split(['/', '\\']) {
        match seg {
            "" | "." => {}
            ".." => {
                if parts.len() > 1 {
                    parts.pop();
                }
            }
            s => parts.push(s),
        }
    }
    let mut out = String::new();
    for (i, p) in parts.iter().enumerate() {
        if i > 0 {
            out.push(sep);
        }
        out.push_str(p);
    }
    out
}

/// A cursor over JSON text, reading only what [`SourceMap::parse`] needs.
struct Reader<'a> {
    s: &'a [u8],
    i: usize,
}

impl Reader<'_> {
    fn peek(&self) -> Option<u8> {
        self.s.get(self.i).copied()
    }

    fn ws(&mut self) {
        while self.peek().is_some_and(|b| b.is_ascii_whitespace()) {
            self.i += 1;
        }
    }

    fn eat(&mut self, b: u8) -> Option<()> {
        (self.peek() == Some(b)).then(|| self.i += 1)
    }

    fn string(&mut self) -> Option<String> {
        self.eat(b'"')?;
        let mut out: Vec<u8> = Vec::new();
        loop {
            let b = self.peek()?;
            self.i += 1;
            match b {
                b'"' => return String::from_utf8(out).ok(),
                b'\\' => {
                    let e = self.peek()?;
                    self.i += 1;
                    match e {
                        b'n' => out.push(b'\n'),
                        b't' => out.push(b'\t'),
                        b'r' => out.push(b'\r'),
                        b'b' => out.push(8),
                        b'f' => out.push(12),
                        b'u' => {
                            let h = core::str::from_utf8(self.s.get(self.i..self.i + 4)?).ok()?;
                            self.i += 4;
                            let c = char::from_u32(u32::from_str_radix(h, 16).ok()?)
                                .unwrap_or('\u{fffd}');
                            let mut buf = [0u8; 4];
                            out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
                        }
                        other => out.push(other),
                    }
                }
                _ => out.push(b),
            }
        }
    }

    /// An array of strings (a `null` element is an empty one, keeping its
    /// index).
    fn strings(&mut self) -> Option<Vec<String>> {
        let mut out = Vec::new();
        self.eat(b'[')?;
        loop {
            self.ws();
            if self.eat(b']').is_some() {
                return Some(out);
            }
            out.push(if self.peek() == Some(b'"') {
                self.string()?
            } else {
                self.skip_value()?;
                String::new()
            });
            self.ws();
            let _ = self.eat(b',');
        }
    }

    /// A non-negative integer.
    fn uint(&mut self) -> Option<u32> {
        let start = self.i;
        while self.peek().is_some_and(|b| b.is_ascii_digit()) {
            self.i += 1;
        }
        core::str::from_utf8(&self.s[start..self.i])
            .ok()?
            .parse()
            .ok()
    }

    fn skip_value(&mut self) -> Option<()> {
        self.ws();
        match self.peek()? {
            b'"' => self.string().map(|_| ()),
            b'{' | b'[' => {
                let mut depth = 0usize;
                loop {
                    match self.peek()? {
                        b'"' => {
                            self.string()?;
                            continue;
                        }
                        b'{' | b'[' => depth += 1,
                        b'}' | b']' => {
                            depth -= 1;
                            if depth == 0 {
                                self.i += 1;
                                return Some(());
                            }
                        }
                        _ => {}
                    }
                    self.i += 1;
                }
            }
            _ => {
                while self
                    .peek()
                    .is_some_and(|b| !matches!(b, b',' | b'}' | b']'))
                {
                    self.i += 1;
                }
                Some(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_and_looks_up() {
        // gen (0,0)->(1,0); (0,9)->(1,9); (1,4)->(2,2); (1,11)->(2,9)
        let m = SourceMap::parse(
            r#"{"version":3,"sourceRoot":"src","sources":["a.ts"],"names":[],"mappings":"AACA,SAAS;IACP,OAAO"}"#,
        )
        .expect("map");
        assert_eq!(m.lookup(0, 0), Some(("src/a.ts", 1, 0)));
        assert_eq!(m.lookup(1, 12), Some(("src/a.ts", 2, 9)));
        assert_eq!(m.lookup(5, 0), Some(("src/a.ts", 2, 9)));
        assert_eq!(m.lookup(0, 3), Some(("src/a.ts", 1, 0)));
    }

    #[test]
    fn reads_index_maps_and_contents() {
        // Section 1 at (0,0): gen (0,0)->a.ts (0,0). Section 2 at (2,4):
        // gen (0,0)->b.ts (1,0), (1,2)->b.ts (2,1).
        let m = SourceMap::parse(
            r#"{"version":3,"sections":[
              {"offset":{"line":0,"column":0},"map":{"version":3,"sources":["a.ts"],"sourcesContent":["let a;\n"],"mappings":"AAAA"}},
              {"offset":{"line":2,"column":4},"map":{"version":3,"sourceRoot":"r","sources":["b.ts",null],"mappings":"AACA;EACC"}}
            ]}"#,
        )
        .expect("index map");
        assert_eq!(m.lookup(0, 5), Some(("a.ts", 0, 0)));
        assert_eq!(m.lookup(2, 3), Some(("a.ts", 0, 0)));
        assert_eq!(m.lookup(2, 4), Some(("r/b.ts", 1, 0)));
        assert_eq!(m.lookup(3, 2), Some(("r/b.ts", 2, 1)));
        assert_eq!(m.content_of("a.ts"), Some("let a;\n"));
        assert_eq!(m.content_of("r/b.ts"), None);
    }

    #[test]
    fn reads_index_sections_by_url() {
        // A section at (1,0) naming `maps/b.map`, whose source is beside it;
        // one naming a map that cannot be read maps nothing.
        let mut fetch = |u: &str| {
            (u == "maps/b.map").then(|| {
                String::from(r#"{"version":3,"sources":["../src/b.ts"],"mappings":"AACA"}"#)
            })
        };
        let m = SourceMap::parse_with(
            r#"{"version":3,"sections":[
              {"offset":{"line":0,"column":0},"url":"maps/missing.map"},
              {"offset":{"line":1,"column":0},"url":"maps/b.map"}
            ]}"#,
            &mut fetch,
        )
        .expect("index map");
        assert_eq!(m.lookup(1, 3), Some(("src/b.ts", 1, 0)));
        assert_eq!(m.lookup(0, 0), None);
        // (Without a fetch, the section is left out.)
        let m = SourceMap::parse(
            r#"{"version":3,"sections":[{"offset":{"line":0,"column":0},"url":"x"}]}"#,
        )
        .expect("index map");
        assert_eq!(m.lookup(0, 0), None);
    }

    #[test]
    fn reads_urls_and_paths() {
        let src = "x();\n//# sourceMappingURL=data:application/json;base64,eyJhIjoxfQ==\n";
        let url = mapping_url(src).expect("url");
        assert_eq!(data_url_text(url).as_deref(), Some(r#"{"a":1}"#));
        assert_eq!(resolve("/a/b/gen.js", "src/orig.ts"), "/a/b/src/orig.ts");
        assert_eq!(resolve("/a/b/gen.js", "../orig.ts"), "/a/orig.ts");
        assert_eq!(
            resolve("file:///a/b/gen.mjs", "orig.ts"),
            "file:///a/b/orig.ts"
        );
        assert_eq!(resolve("C:\\a\\gen.js", "o.ts"), "C:\\a\\o.ts");
        assert_eq!(file_path("file:///C:/a/b%20c/o.ts"), "C:\\a\\b c\\o.ts");
        assert_eq!(file_path("file:///a/b/o.ts"), "/a/b/o.ts");
    }
}
