//! A set of names for the compiler's scope scans (free variables, captures,
//! writes).
//!
//! The scans add a name for every identifier reference they meet, so adding
//! one already present must be cheap: a hash and a probe, no allocation and
//! no ordered comparisons. A name is copied only the first time it is added.
//! The set keeps its names in the order they were first added (a scan's
//! order, so deterministic); callers that need them sorted sort them.
//!
//! Pure, safe `alloc`-only Rust.

use alloc::string::String;
use alloc::vec::Vec;

/// Up to this many names, a lookup scans the stored hashes; past it, an
/// open-addressing index is kept.
const LINEAR_MAX: usize = 8;

/// A set of names (see the module documentation).
#[derive(Clone, Default, Debug)]
pub(crate) struct NameSet {
    /// The names, in the order first added.
    names: Vec<String>,
    /// `hashes[i]` is `names[i]`'s hash.
    hashes: Vec<u32>,
    /// Past [`LINEAR_MAX`] names: a power-of-two table of `index + 1` into
    /// `names` (0 marks an empty slot), at most half full.
    index: Vec<u32>,
}

/// The hash of `name` (FNV-1a over its bytes; names are short).
fn hash(name: &str) -> u32 {
    let mut h: u32 = 0x811c_9dc5;
    for &b in name.as_bytes() {
        h = (h ^ u32::from(b)).wrapping_mul(0x0100_0193);
    }
    h
}

impl NameSet {
    /// An empty set.
    #[must_use]
    pub(crate) const fn new() -> Self {
        Self {
            names: Vec::new(),
            hashes: Vec::new(),
            index: Vec::new(),
        }
    }

    /// How many names the set holds.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn len(&self) -> usize {
        self.names.len()
    }

    /// The position of `name` (with hash `h`) in `names`.
    fn find(&self, name: &str, h: u32) -> Option<usize> {
        if self.index.is_empty() {
            return self
                .hashes
                .iter()
                .zip(&self.names)
                .position(|(&k, n)| k == h && n == name);
        }
        let mask = self.index.len() - 1;
        let mut slot = h as usize & mask;
        loop {
            match self.index[slot] {
                0 => return None,
                i => {
                    let i = i as usize - 1;
                    if self.hashes[i] == h && self.names[i] == name {
                        return Some(i);
                    }
                }
            }
            slot = (slot + 1) & mask;
        }
    }

    /// Rebuilds the index for the current names (none while they are few).
    fn reindex(&mut self) {
        self.index.clear();
        if self.names.len() <= LINEAR_MAX {
            return;
        }
        let cap = (self.names.len() * 2).next_power_of_two().max(32);
        self.index.resize(cap, 0);
        for i in 0..self.names.len() {
            self.place(i);
        }
    }

    /// Enters `names[i]` into the index.
    fn place(&mut self, i: usize) {
        let mask = self.index.len() - 1;
        let mut slot = self.hashes[i] as usize & mask;
        while self.index[slot] != 0 {
            slot = (slot + 1) & mask;
        }
        self.index[slot] = u32::try_from(i + 1).unwrap_or(u32::MAX);
    }

    /// Appends `name` (with hash `h`), known absent.
    fn push(&mut self, name: String, h: u32) {
        self.names.push(name);
        self.hashes.push(h);
        let n = self.names.len();
        if self.index.is_empty() {
            if n > LINEAR_MAX {
                self.reindex();
            }
        } else if n * 2 > self.index.len() {
            self.reindex();
        } else {
            self.place(n - 1);
        }
    }

    /// Adds `name`; `true` when it was not there yet.
    pub(crate) fn add(&mut self, name: &str) -> bool {
        let h = hash(name);
        if self.find(name, h).is_some() {
            return false;
        }
        self.push(String::from(name), h);
        true
    }

    /// Adds `name` (owned); `true` when it was not there yet.
    pub(crate) fn insert(&mut self, name: String) -> bool {
        let h = hash(&name);
        if self.find(&name, h).is_some() {
            return false;
        }
        self.push(name, h);
        true
    }

    /// Whether the set holds `name`.
    #[must_use]
    pub(crate) fn contains(&self, name: &str) -> bool {
        self.find(name, hash(name)).is_some()
    }

    /// Removes `name`; `true` when it was there.
    pub(crate) fn remove(&mut self, name: &str) -> bool {
        let Some(i) = self.find(name, hash(name)) else {
            return false;
        };
        self.names.remove(i);
        self.hashes.remove(i);
        self.reindex();
        true
    }

    /// Adds every name of `other`.
    pub(crate) fn extend_from(&mut self, other: &NameSet) {
        for (n, &h) in other.names.iter().zip(&other.hashes) {
            if self.find(n, h).is_none() {
                self.push(n.clone(), h);
            }
        }
    }

    /// The names, in the order first added.
    pub(crate) fn iter(&self) -> impl Iterator<Item = &str> + '_ {
        self.names.iter().map(String::as_str)
    }
}

impl Extend<String> for NameSet {
    fn extend<I: IntoIterator<Item = String>>(&mut self, iter: I) {
        for n in iter {
            self.insert(n);
        }
    }
}

impl<'a> Extend<&'a str> for NameSet {
    fn extend<I: IntoIterator<Item = &'a str>>(&mut self, iter: I) {
        for n in iter {
            self.add(n);
        }
    }
}

impl IntoIterator for NameSet {
    type Item = String;
    type IntoIter = alloc::vec::IntoIter<String>;
    fn into_iter(self) -> Self::IntoIter {
        self.names.into_iter()
    }
}

/// Where a scan puts the names it finds: a [`NameSet`], or an ordered set
/// for callers that iterate the names sorted.
pub(crate) trait NameSink {
    /// Adds `name`.
    fn add_name(&mut self, name: &str);
}

impl NameSink for NameSet {
    fn add_name(&mut self, name: &str) {
        self.add(name);
    }
}

impl NameSink for alloc::collections::BTreeSet<String> {
    fn add_name(&mut self, name: &str) {
        if !self.contains(name) {
            self.insert(String::from(name));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::format;

    #[test]
    fn add_find_remove() {
        let mut s = NameSet::new();
        for round in 0..2 {
            for i in 0..100 {
                assert_eq!(s.add(&format!("n{i}")), round == 0);
            }
        }
        assert_eq!(s.len(), 100);
        assert!(s.contains("n42") && !s.contains("n100"));
        assert!(s.remove("n42") && !s.remove("n42"));
        assert!(!s.contains("n42") && s.contains("n43") && s.contains("n99"));
        assert_eq!(s.len(), 99);
        let names: Vec<&str> = s.iter().take(3).collect();
        assert_eq!(names, ["n0", "n1", "n2"]);
        let mut t = NameSet::new();
        t.add("x");
        t.add("n7");
        t.extend_from(&s);
        assert_eq!(t.len(), 100);
        assert!(t.contains("x"));
        let mut small = NameSet::new();
        small.insert(String::from("a"));
        small.add("b");
        assert!(small.remove("a") && small.contains("b") && !small.contains("a"));
        assert!(small.add("") && small.contains(""));
    }
}
