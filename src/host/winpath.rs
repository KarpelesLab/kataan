//! Windows path semantics (`path.win32`) and the platform-aware `file:`
//! URL ↔ path conversions of `url.fileURLToPath` / `pathToFileURL`.
//!
//! Pure string functions, with the platform a parameter where it matters,
//! so the Windows behaviour is unit-tested on every host.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

fn is_sep(c: u8) -> bool {
    c == b'/' || c == b'\\'
}

/// The root of a Windows path and where the rest starts: `(device,
/// absolute, rest_start)`. `device` is `C:` or `\\server\share` (empty when
/// there is none); `absolute` whether a separator follows it (always, for a
/// UNC root).
fn split_root(p: &str) -> (String, bool, usize) {
    let b = p.as_bytes();
    if b.is_empty() {
        return (String::new(), false, 0);
    }
    if is_sep(b[0]) {
        // `\\server\share\…` (also `\\?\…` / `\\.\…`).
        if b.len() > 1 && is_sep(b[1]) {
            let mut j = 2;
            let start = j;
            while j < b.len() && !is_sep(b[j]) {
                j += 1;
            }
            if j < b.len() && j != start {
                let server = &p[start..j];
                while j < b.len() && is_sep(b[j]) {
                    j += 1;
                }
                let share_start = j;
                while j < b.len() && !is_sep(b[j]) {
                    j += 1;
                }
                if j == b.len() {
                    return (format!("\\\\{server}\\{}", &p[share_start..]), true, j);
                }
                if j != share_start {
                    return (format!("\\\\{server}\\{}", &p[share_start..j]), true, j);
                }
            }
        }
        return (String::new(), true, 1);
    }
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        let device = p[..2].to_string();
        if b.len() > 2 && is_sep(b[2]) {
            return (device, true, 3);
        }
        return (device, false, 2);
    }
    (String::new(), false, 0)
}

/// Resolves `.` / `..` in the separator-split `tail`.
fn normalize_tail(tail: &str, allow_above_root: bool) -> String {
    let mut out: Vec<&str> = Vec::new();
    for seg in tail.split(['/', '\\']) {
        match seg {
            "" | "." => {}
            ".." => {
                if out.last().is_some_and(|s| *s != "..") {
                    out.pop();
                } else if allow_above_root {
                    out.push("..");
                }
            }
            s => out.push(s),
        }
    }
    out.join("\\")
}

/// `path.win32.normalize`.
#[must_use]
pub fn normalize(p: &str) -> String {
    if p.is_empty() {
        return ".".to_string();
    }
    let (device, absolute, start) = split_root(p);
    let unc = device.starts_with("\\\\");
    let mut tail = normalize_tail(&p[start..], !absolute);
    if tail.is_empty() && !absolute {
        tail = ".".to_string();
    }
    if !tail.is_empty() && p.as_bytes().last().is_some_and(|&c| is_sep(c)) {
        tail.push('\\');
    }
    if unc {
        return format!("{device}\\{tail}");
    }
    if absolute {
        format!("{device}\\{tail}")
    } else {
        format!("{device}{tail}")
    }
}

/// `path.win32.isAbsolute`.
#[must_use]
pub fn is_absolute(p: &str) -> bool {
    split_root(p).1
}

/// `path.win32.join`.
#[must_use]
pub fn join(parts: &[String]) -> String {
    let joined: Vec<&str> = parts
        .iter()
        .map(String::as_str)
        .filter(|s| !s.is_empty())
        .collect();
    if joined.is_empty() {
        return ".".to_string();
    }
    normalize(&joined.join("\\"))
}

/// `path.win32.resolve`, with `cwd` the working directory.
#[must_use]
pub fn resolve(parts: &[String], cwd: &str) -> String {
    let mut device = String::new();
    let mut tail = String::new();
    let mut absolute = false;
    let all = core::iter::once(cwd).chain(parts.iter().map(String::as_str));
    let items: Vec<&str> = all.collect();
    for p in items.iter().rev() {
        if p.is_empty() {
            continue;
        }
        let (dev, abs, start) = split_root(p);
        if !dev.is_empty() && !device.is_empty() && !dev.eq_ignore_ascii_case(&device) {
            // A path on another drive than the one already chosen.
            continue;
        }
        if device.is_empty() {
            device = dev;
        }
        if !absolute {
            tail = if tail.is_empty() {
                p[start..].to_string()
            } else {
                format!("{}\\{tail}", &p[start..])
            };
            absolute = abs;
        }
        if absolute && !device.is_empty() {
            break;
        }
    }
    let tail = normalize_tail(&tail, !absolute);
    let s = if absolute {
        format!("{device}\\{tail}")
    } else {
        format!("{device}{tail}")
    };
    if s.is_empty() { ".".to_string() } else { s }
}

/// The length of the root of `p` as `dirname` keeps it.
fn root_len(p: &str) -> usize {
    let (device, absolute, start) = split_root(p);
    if device.starts_with("\\\\") {
        // The UNC root includes its trailing separator, when present.
        return start.min(p.len()) + usize::from(start < p.len());
    }
    let _ = absolute;
    start
}

/// `path.win32.dirname`.
#[must_use]
pub fn dirname(p: &str) -> String {
    if p.is_empty() {
        return ".".to_string();
    }
    let b = p.as_bytes();
    let root = root_len(p);
    if root == p.len() {
        return p.to_string();
    }
    let mut end = b.len();
    while end > root && is_sep(b[end - 1]) {
        end -= 1;
    }
    while end > root && !is_sep(b[end - 1]) {
        end -= 1;
    }
    while end > root && is_sep(b[end - 1]) {
        end -= 1;
    }
    if end == 0 {
        return ".".to_string();
    }
    if end <= root {
        return p[..root].to_string();
    }
    p[..end].to_string()
}

/// `path.win32.basename`.
#[must_use]
pub fn basename(p: &str, ext: Option<&str>) -> String {
    let root = split_root(p).2.min(p.len());
    let rest = p[root..].trim_end_matches(['/', '\\']);
    let base = rest.rsplit(['/', '\\']).next().unwrap_or("");
    match ext {
        Some(e) if !e.is_empty() && base != e && base.ends_with(e) => {
            base[..base.len() - e.len()].to_string()
        }
        _ => base.to_string(),
    }
}

/// `path.win32.extname`.
#[must_use]
pub fn extname(p: &str) -> String {
    let base = basename(p, None);
    match base.rfind('.') {
        Some(0) | None => String::new(),
        Some(i) => base[i..].to_string(),
    }
}

/// `path.win32.relative` (case-insensitive, as Windows paths are).
#[must_use]
pub fn relative(from: &str, to: &str, cwd: &str) -> String {
    let f = resolve(&[from.to_string()], cwd);
    let t = resolve(&[to.to_string()], cwd);
    if f.eq_ignore_ascii_case(&t) {
        return String::new();
    }
    let (fd, _, fs) = split_root(&f);
    let (td, _, ts) = split_root(&t);
    if !fd.eq_ignore_ascii_case(&td) {
        return t;
    }
    let fp: Vec<&str> = f[fs..].split('\\').filter(|s| !s.is_empty()).collect();
    let tp: Vec<&str> = t[ts..].split('\\').filter(|s| !s.is_empty()).collect();
    let mut i = 0;
    while i < fp.len() && i < tp.len() && fp[i].eq_ignore_ascii_case(tp[i]) {
        i += 1;
    }
    let mut out: Vec<&str> = alloc::vec![".."; fp.len() - i];
    out.extend_from_slice(&tp[i..]);
    out.join("\\")
}

/// `path.win32.parse`: `(root, dir, base, ext, name)`.
#[must_use]
pub fn parse(p: &str) -> (String, String, String, String, String) {
    let root = p[..root_len(p).min(p.len())].to_string();
    let base = basename(p, None);
    let ext = extname(p);
    let name = base[..base.len() - ext.len()].to_string();
    let dir = if base.is_empty() || p.len() <= root.len() {
        root.clone()
    } else {
        dirname(p)
    };
    (root, dir, base, ext, name)
}

/// `path.win32.toNamespacedPath`.
#[must_use]
pub fn to_namespaced(p: &str, cwd: &str) -> String {
    if p.is_empty() {
        return String::new();
    }
    let r = resolve(&[p.to_string()], cwd);
    let (device, _, _) = split_root(&r);
    if let Some(unc) = device.strip_prefix("\\\\")
        && !unc.starts_with(['?', '.'])
    {
        return format!("\\\\?\\UNC\\{}", &r[2..]);
    }
    if device.len() == 2 && is_absolute(&r) {
        return format!("\\\\?\\{r}");
    }
    p.to_string()
}

/// A path without Windows' verbatim prefix: `\\?\C:\x` is `C:\x` and
/// `\\?\UNC\server\share` is `\\server\share` (what
/// `std::fs::canonicalize` returns on Windows, which Node never shows).
#[must_use]
pub fn strip_verbatim(p: &str) -> String {
    if let Some(rest) = p.strip_prefix("\\\\?\\") {
        if let Some(unc) = rest.strip_prefix("UNC\\") {
            return format!("\\\\{unc}");
        }
        let b = rest.as_bytes();
        if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
            return rest.to_string();
        }
    }
    p.to_string()
}

/// [`strip_verbatim`] for a `PathBuf` (a no-op off Windows).
#[cfg(feature = "std")]
#[must_use]
pub fn clean_path(p: std::path::PathBuf) -> std::path::PathBuf {
    if cfg!(windows) {
        std::path::PathBuf::from(strip_verbatim(&p.to_string_lossy()))
    } else {
        p
    }
}

/// Percent-encodes `s` for a `file:` URL path (controls, space, `"#%<>?`,
/// backtick, braces and non-ASCII bytes).
fn encode_url_path(s: &str, out: &mut String) {
    for &b in s.as_bytes() {
        if b <= b' ' || b >= 0x7f || b"\"#%<>?`{}".contains(&b) {
            out.push_str(&format!("%{b:02X}"));
        } else {
            out.push(char::from(b));
        }
    }
}

/// The `file:` URL of absolute path `path` (`url.pathToFileURL`): on
/// Windows `C:\a\b` is `file:///C:/a/b` and `\\server\share\p` is
/// `file://server/share/p`.
#[must_use]
pub fn path_to_file_url(path: &str, windows: bool) -> String {
    let mut url = String::from("file://");
    if windows {
        let p = strip_verbatim(path).replace('\\', "/");
        if let Some(unc) = p.strip_prefix("//") {
            let (host, rest) = unc.split_once('/').unwrap_or((unc, ""));
            url.push_str(host);
            url.push('/');
            encode_url_path(rest, &mut url);
        } else {
            if !p.starts_with('/') {
                url.push('/');
            }
            encode_url_path(&p, &mut url);
        }
    } else {
        encode_url_path(path, &mut url);
    }
    url
}

/// Why a `file:` URL names no path.
#[derive(Debug, PartialEq, Eq)]
pub struct UrlPathError {
    /// The Node error code (`ERR_INVALID_FILE_URL_HOST`, …).
    pub code: &'static str,
    /// Its message.
    pub message: String,
}

fn url_error(code: &'static str, message: &str) -> UrlPathError {
    UrlPathError {
        code,
        message: message.to_string(),
    }
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |c: u8| char::from(c).to_digit(16);
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(h), Some(l)) = (hex(bytes[i + 1]), hex(bytes[i + 2]))
        {
            out.push((h * 16 + l) as u8);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The path a `file:` URL names (`url.fileURLToPath`; `url` is the whole
/// URL, `file://…`). Windows: `file:///C:/a` is `C:\a`, `file://h/s/p` is
/// `\\h\s\p`; elsewhere a host other than `localhost` is an error.
///
/// # Errors
/// A URL that is not `file:`, has a host (off Windows), encodes a
/// separator, or (on Windows) is not absolute.
pub fn file_url_to_path(url: &str, windows: bool) -> Result<String, UrlPathError> {
    let Some(rest) = url.strip_prefix("file://").or_else(|| {
        url.get(..7)
            .filter(|s| s.eq_ignore_ascii_case("file://"))
            .map(|_| &url[7..])
    }) else {
        return Err(url_error(
            "ERR_INVALID_URL_SCHEME",
            "The URL must be of scheme file",
        ));
    };
    let rest = rest.split(['?', '#']).next().unwrap_or("");
    let (host, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ""),
    };
    let host = if host.eq_ignore_ascii_case("localhost") {
        ""
    } else {
        host
    };
    let lower = path.to_ascii_lowercase();
    if windows {
        if lower.contains("%2f") || lower.contains("%5c") {
            return Err(url_error(
                "ERR_INVALID_FILE_URL_PATH",
                "File URL path must not include encoded \\ or / characters",
            ));
        }
        let p = percent_decode(path).replace('/', "\\");
        if !host.is_empty() {
            return Ok(format!("\\\\{host}{p}"));
        }
        let b = p.as_bytes();
        if b.len() < 3 || !b[1].is_ascii_alphabetic() || b[2] != b':' {
            return Err(url_error(
                "ERR_INVALID_FILE_URL_PATH",
                "File URL path must be absolute",
            ));
        }
        return Ok(p[1..].to_string());
    }
    if !host.is_empty() {
        let os = match std::env::consts::OS {
            "macos" => "darwin",
            os => os,
        };
        return Err(UrlPathError {
            code: "ERR_INVALID_FILE_URL_HOST",
            message: format!("File URL host must be \"localhost\" or empty on {os}"),
        });
    }
    if lower.contains("%2f") {
        return Err(url_error(
            "ERR_INVALID_FILE_URL_PATH",
            "File URL path must not include encoded / characters",
        ));
    }
    Ok(percent_decode(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn win32_paths() {
        assert_eq!(normalize("C:/a//b/../c/."), "C:\\a\\c");
        assert_eq!(normalize("C:a/../.."), "C:..");
        assert_eq!(normalize("\\\\srv\\share\\x\\..\\y"), "\\\\srv\\share\\y");
        assert_eq!(normalize("a/b/"), "a\\b\\");
        assert_eq!(normalize(""), ".");
        assert!(is_absolute("C:\\x") && is_absolute("C:/x") && is_absolute("\\\\s\\h\\p"));
        assert!(is_absolute("\\x") && !is_absolute("C:x") && !is_absolute("x/y"));
        assert_eq!(join(&s(&["C:\\a", "b/c", "..", "d.js"])), "C:\\a\\b\\d.js");
        assert_eq!(resolve(&s(&["x", "y"]), "D:\\cwd"), "D:\\cwd\\x\\y");
        assert_eq!(resolve(&s(&["C:\\a", "b", "\\c"]), "D:\\cwd"), "C:\\c");
        assert_eq!(
            resolve(&s(&["D:\\a\\kataan", "testdata/node\\app/main.js"]), "C:\\"),
            "D:\\a\\kataan\\testdata\\node\\app\\main.js"
        );
        assert_eq!(dirname("C:\\a\\b.js"), "C:\\a");
        assert_eq!(dirname("C:\\a"), "C:\\");
        assert_eq!(dirname("C:\\"), "C:\\");
        assert_eq!(dirname("\\\\srv\\share\\f"), "\\\\srv\\share\\");
        assert_eq!(dirname("a"), ".");
        assert_eq!(basename("C:\\a\\b.js", Some(".js")), "b");
        assert_eq!(basename("D:\\x/y\\", None), "y");
        assert_eq!(extname("C:\\a.b\\c.tar.gz"), ".gz");
        assert_eq!(relative("C:\\a\\b", "C:\\A\\c\\d", "C:\\"), "..\\c\\d");
        assert_eq!(relative("C:\\a", "D:\\b", "C:\\"), "D:\\b");
        assert_eq!(
            parse("C:\\p\\f.txt"),
            (
                "C:\\".into(),
                "C:\\p".into(),
                "f.txt".into(),
                ".txt".into(),
                "f".into()
            )
        );
        assert_eq!(to_namespaced("C:\\x", "C:\\"), "\\\\?\\C:\\x");
        assert_eq!(strip_verbatim("\\\\?\\D:\\a\\b"), "D:\\a\\b");
        assert_eq!(strip_verbatim("\\\\?\\UNC\\s\\p"), "\\\\s\\p");
        assert_eq!(strip_verbatim("/usr/x"), "/usr/x");
    }

    #[test]
    fn file_urls() {
        assert_eq!(path_to_file_url("/a b/c#d", false), "file:///a%20b/c%23d");
        assert_eq!(
            path_to_file_url("D:\\a\\kataan\\x.mjs", true),
            "file:///D:/a/kataan/x.mjs"
        );
        assert_eq!(
            path_to_file_url("\\\\?\\D:\\a\\x.mjs", true),
            "file:///D:/a/x.mjs"
        );
        assert_eq!(
            path_to_file_url("\\\\srv\\share\\p q", true),
            "file://srv/share/p%20q"
        );
        assert_eq!(
            file_url_to_path("file:///a%20b/c", false),
            Ok("/a b/c".into())
        );
        assert_eq!(
            file_url_to_path("file://localhost/x", false),
            Ok("/x".into())
        );
        assert_eq!(
            file_url_to_path("file://h/x", false).unwrap_err().code,
            "ERR_INVALID_FILE_URL_HOST"
        );
        assert_eq!(
            file_url_to_path("file:///D:/a/b%20c.js", true),
            Ok("D:\\a\\b c.js".into())
        );
        assert_eq!(
            file_url_to_path("file://srv/share/p", true),
            Ok("\\\\srv\\share\\p".into())
        );
        assert_eq!(
            file_url_to_path("file:///a/b", true).unwrap_err().code,
            "ERR_INVALID_FILE_URL_PATH"
        );
        assert_eq!(
            file_url_to_path("http://x/", false).unwrap_err().code,
            "ERR_INVALID_URL_SCHEME"
        );
    }
}
