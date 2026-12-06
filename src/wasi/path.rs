//! Capability-confined path resolution.
//!
//! A guest path is always relative to a directory descriptor, and may only
//! name things *beneath* that directory. Resolution never hands a guest
//! string to the host OS: it walks the path one component at a time from the
//! descriptor's host directory, keeping its own stack of components —
//!
//! - an absolute path, or a `..` that would climb above the descriptor's
//!   directory, is `ENOTCAPABLE`;
//! - every symbolic link met on the way (and the last component's, when the
//!   lookup follows links) is read and spliced into the walk *as guest
//!   text*, so a link is confined exactly like a path the guest wrote: an
//!   absolute target or one that climbs out is `ENOTCAPABLE`, a cycle is
//!   `ELOOP` after [`MAX_SYMLINKS`] expansions;
//! - components that the host would read as something other than one name
//!   (a NUL byte anywhere; `\` and `:` on Windows, where they are separators
//!   or drive/stream syntax) are rejected.
//!
//! What comes out is a host path built by pushing checked names onto the
//! descriptor's directory. The residual risk is the classic one of
//! path-based sandboxes: another *host* process racing to swap a checked
//! directory for a symlink between the check and the use. Guests cannot do
//! that to each other through this API (every link they create is checked
//! when used).

use super::abi::{EILSEQ, EINVAL, ELOOP, ENAMETOOLONG, ENOENT, ENOTCAPABLE, ENOTDIR, Errno};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::string::{String, ToString};
use std::vec::Vec;

/// How many symbolic links one lookup may expand (Linux's `MAXSYMLINKS`).
pub(crate) const MAX_SYMLINKS: u32 = 40;

/// A resolved guest path.
#[derive(Debug)]
pub(crate) struct Resolved {
    /// The host path (the descriptor's directory plus checked names).
    pub(crate) host: PathBuf,
    /// The components beneath the descriptor's directory (empty: the
    /// directory itself).
    pub(crate) parts: Vec<String>,
    /// The guest path ended in `/`: its target must be a directory.
    pub(crate) trailing_slash: bool,
}

impl Resolved {
    /// Whether this is the descriptor's directory itself.
    pub(crate) fn is_root(&self) -> bool {
        self.parts.is_empty()
    }
}

/// Splits `target` (a symlink's contents or a guest path) into components.
/// `Err(ENOTCAPABLE)` for an absolute path.
fn split(target: &str) -> Result<impl Iterator<Item = &str>, Errno> {
    if target.starts_with('/') || is_host_absolute(target) {
        return Err(ENOTCAPABLE);
    }
    Ok(target.split('/'))
}

/// Whether `s` would be an absolute (or drive-relative) path to the host.
#[cfg(windows)]
fn is_host_absolute(s: &str) -> bool {
    let b = s.as_bytes();
    s.starts_with('\\') || (b.len() >= 2 && b[1] == b':')
}

#[cfg(not(windows))]
fn is_host_absolute(_: &str) -> bool {
    false
}

/// Checks one name for host-safety.
fn check_name(name: &str) -> Result<(), Errno> {
    if name.contains('\0') {
        return Err(EILSEQ);
    }
    if cfg!(windows) && (name.contains('\\') || name.contains(':')) {
        return Err(EINVAL);
    }
    if name.len() > 255 {
        return Err(ENAMETOOLONG);
    }
    Ok(())
}

/// Turns the bytes of a guest path into a string (`EILSEQ` when they are not
/// UTF-8, `EINVAL` for an interior NUL).
pub(crate) fn guest_str(bytes: &[u8]) -> Result<&str, Errno> {
    let s = core::str::from_utf8(bytes).map_err(|_| EILSEQ)?;
    if s.contains('\0') {
        return Err(EINVAL);
    }
    Ok(s)
}

/// Builds the host path for `parts` under `root`.
pub(crate) fn host_path(root: &Path, parts: &[String]) -> PathBuf {
    let mut p = root.to_path_buf();
    for c in parts {
        p.push(c);
    }
    p
}

/// A symlink's target as guest text (host separators turned into `/`).
pub(crate) fn link_text(target: &Path) -> String {
    let s = target.to_string_lossy();
    if cfg!(windows) {
        s.replace('\\', "/")
    } else {
        s.into_owned()
    }
}

/// Resolves guest `path` beneath the host directory `root`. Every
/// intermediate symlink is followed (confined); the last component's link is
/// followed only when `follow` is set (or the path ends in `/`).
pub(crate) fn resolve(root: &Path, path: &str, follow: bool) -> Result<Resolved, Errno> {
    if path.is_empty() {
        return Err(ENOENT);
    }
    let trailing_slash = path.ends_with('/');
    let mut queue: VecDeque<String> = VecDeque::new();
    for c in split(path)? {
        queue.push_back(c.to_string());
    }
    let mut parts: Vec<String> = Vec::new();
    let mut links = 0u32;
    // A trailing slash makes the last component's link followed too (the
    // target must be a directory, so the link itself cannot be meant).
    let follow_last = follow || trailing_slash;
    while let Some(c) = queue.pop_front() {
        match c.as_str() {
            "" | "." => continue,
            ".." => {
                if parts.pop().is_none() {
                    return Err(ENOTCAPABLE);
                }
                continue;
            }
            _ => {}
        }
        check_name(&c)?;
        // Whether more real names follow (`a/.` still requires `a` to be a
        // directory, so only empty/`.` tails count as "last").
        let last = queue.iter().all(|q| q.is_empty() || q == ".");
        let mut probe = host_path(root, &parts);
        probe.push(&c);
        let meta = std::fs::symlink_metadata(&probe);
        match meta {
            Ok(m) if m.file_type().is_symlink() && (!last || follow_last) => {
                links += 1;
                if links > MAX_SYMLINKS {
                    return Err(ELOOP);
                }
                let target = std::fs::read_link(&probe).map_err(|e| super::abi::from_io(&e))?;
                let text = link_text(&target);
                if text.is_empty() {
                    return Err(ENOENT);
                }
                let comps: Vec<String> = split(&text)?.map(ToString::to_string).collect();
                for t in comps.into_iter().rev() {
                    queue.push_front(t);
                }
                continue;
            }
            Ok(m) if !last && !m.is_dir() => return Err(ENOTDIR),
            Ok(_) => {}
            Err(_) if !last => return Err(ENOENT),
            Err(_) => {}
        }
        parts.push(c);
    }
    let host = host_path(root, &parts);
    Ok(Resolved {
        host,
        parts,
        trailing_slash,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_escapes() {
        let dir = std::env::temp_dir();
        assert_eq!(resolve(&dir, "/etc", true).unwrap_err(), ENOTCAPABLE);
        assert_eq!(resolve(&dir, "..", true).unwrap_err(), ENOTCAPABLE);
        assert_eq!(resolve(&dir, ".//..", true).unwrap_err(), ENOTCAPABLE);
        // A missing intermediate directory is reported before the climb.
        assert_eq!(
            resolve(&dir, "kataan-missing/../..", true).unwrap_err(),
            ENOENT
        );
        assert_eq!(resolve(&dir, "", true).unwrap_err(), ENOENT);
        assert!(resolve(&dir, ".", true).unwrap().is_root());
    }
}
